//! How an S3 bucket's credentials are found: the four forms of a bucket row's
//! `credential` text, turned into an AWS credentials provider.
//!
//! | Reference                          | Where the key comes from                                  |
//! |------------------------------------|-----------------------------------------------------------|
//! | `default-chain`                    | the SDK's standard chain, the one SES and the stores use  |
//! | `env:<PREFIX>`                     | `<PREFIX>_ACCESS_KEY_ID` and `<PREFIX>_SECRET_ACCESS_KEY` |
//! | `secrets-manager:<arn>`            | a secret holding `{access_key_id, secret_access_key}`     |
//! | `assume-role:<arn>[ <external id>]`| an STS role assumed over the default chain                |
//!
//! **Privacy.** Every [`CredentialError`] holds only text that is not secret by
//! construction (a variable's name, an AWS error *code*, a fixed phrase), the pattern
//! of the store credentials' `CredentialError`. A [`CredentialRef`] prints without its
//! ARN or external id. A key read here lives in an `aws_credential_types::Credentials`,
//! whose `Debug` redacts the secret, and in nothing else.
//!
//! The environment and the AWS clients sit behind [`AwsAccess`], so tests supply their
//! own variables and a mocked secret reader.

use std::sync::Arc;

use aws_config::sts::AssumeRoleProvider;
use aws_credential_types::provider::SharedCredentialsProvider;
use aws_credential_types::Credentials;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

use crate::attachments::store::AttachmentError;
use crate::stores::{aws_secret_reader, Environment, LazySdk, SecretReader, StoreCredentialError};

/// The session name every assumed role carries, so the role's trail names this server.
const SESSION_NAME: &str = "okf-mcp-attachments";

/// The `credential` of a bucket that uses the ambient chain.
const DEFAULT_CHAIN: &str = "default-chain";

/// Why a bucket's credentials could not be found. Every field is non-secret by
/// construction, so `Display` and `Debug` are safe to log.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CredentialError {
    /// The row's `credential` is not one of the four forms.
    #[error("the credential reference is malformed (an assume-role external id follows a space)")]
    BadReference,
    /// An `env:` credential's variable is unset or empty.
    #[error("the variable {variable} is not set")]
    EnvUnset {
        /// The variable's name (derived from the row's reference; not a secret).
        variable: String,
    },
    /// Secrets Manager failed. Only the code is kept: the message can name the ARN.
    #[error("{service} answered {code}")]
    Service {
        /// The AWS service.
        service: &'static str,
        /// The error code, or a fixed word when it has none.
        code: String,
    },
    /// What was found has the wrong shape. Never carries the content.
    #[error("{what} is malformed")]
    Malformed {
        /// What is malformed, as a fixed phrase.
        what: &'static str,
    },
    /// The role could not be assumed.
    #[error("the role could not be assumed: {reason}")]
    AssumeRole {
        /// A fixed phrase.
        reason: &'static str,
    },
}

impl From<StoreCredentialError> for CredentialError {
    /// Keeps the secret reader's non-secret code or phrase.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps one error to another, no I/O")
    )]
    fn from(error: StoreCredentialError) -> Self {
        match error {
            StoreCredentialError::EnvUnset { variable } => CredentialError::EnvUnset { variable },
            StoreCredentialError::Service { service, code } => {
                CredentialError::Service { service, code }
            }
            StoreCredentialError::Malformed { what } => CredentialError::Malformed { what },
            StoreCredentialError::Signing { .. } => CredentialError::Malformed {
                what: "the secret's value",
            },
        }
    }
}

impl From<CredentialError> for AttachmentError {
    /// A credential failure is the bucket being unavailable; the text stays non-secret.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps one error to another, no I/O")
    )]
    fn from(error: CredentialError) -> Self {
        AttachmentError::Unavailable(format!("credentials: {error}"))
    }
}

/// A parsed `credential` reference.
#[derive(Clone, PartialEq, Eq)]
pub enum CredentialRef {
    /// `default-chain`.
    DefaultChain,
    /// `env:<PREFIX>`.
    Env {
        /// The variables' common prefix.
        prefix: String,
    },
    /// `secrets-manager:<arn>`.
    SecretsManager {
        /// The secret's ARN.
        arn: String,
    },
    /// `assume-role:<arn>[ <external id>]`.
    AssumeRole {
        /// The role's ARN.
        arn: String,
        /// The external id the role's trust policy asks for, if any.
        external_id: Option<String>,
    },
}

impl std::fmt::Debug for CredentialRef {
    /// Names the form and withholds the ARN and the external id.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a Debug impl")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CredentialRef::DefaultChain => formatter.write_str("DefaultChain"),
            CredentialRef::Env { prefix } => formatter
                .debug_struct("Env")
                .field("prefix", prefix)
                .finish(),
            CredentialRef::SecretsManager { .. } => formatter.write_str("SecretsManager"),
            CredentialRef::AssumeRole { .. } => formatter.write_str("AssumeRole"),
        }
    }
}

impl CredentialRef {
    /// Parses a bucket row's `credential`.
    ///
    /// # Arguments
    /// * `text` - the row's `credential`.
    ///
    /// # Returns
    /// The parsed reference.
    ///
    /// # Errors
    /// [`CredentialError::BadReference`] for anything but the four forms: an `env:` prefix
    /// is letters, digits and underscores; an ARN starts with `arn:`.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn parse(text: &str) -> Result<Self, CredentialError> {
        if text == DEFAULT_CHAIN {
            return Ok(CredentialRef::DefaultChain);
        }
        let (form, rest) = text.split_once(':').ok_or(CredentialError::BadReference)?;
        let is_arn = |arn: &str| arn.starts_with("arn:") && arn.len() > "arn:".len();
        match form {
            "env"
                if !rest.is_empty()
                    && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') =>
            {
                Ok(CredentialRef::Env {
                    prefix: rest.to_string(),
                })
            }
            "secrets-manager" if is_arn(rest) => Ok(CredentialRef::SecretsManager {
                arn: rest.to_string(),
            }),
            "assume-role" => {
                // IAM allows commas in a role name, path and external id, so a comma
                // cannot end the ARN. A space is in none of them: the ARN ends at the
                // first one.
                let (arn, external_id) = match rest.split_once(' ') {
                    Some((arn, id)) => (arn, Some(id)),
                    None => (rest, None),
                };
                if !is_arn(arn) || external_id.is_some_and(str::is_empty) {
                    return Err(CredentialError::BadReference);
                }
                Ok(CredentialRef::AssumeRole {
                    arn: arn.to_string(),
                    external_id: external_id.map(str::to_string),
                })
            }
            _ => Err(CredentialError::BadReference),
        }
    }
}

/// The JSON a `secrets-manager:` secret holds. Other keys are ignored.
#[derive(Deserialize)]
struct KeyPairJson {
    access_key_id: String,
    secret_access_key: String,
}

/// The environment and the AWS clients a bucket's credentials are resolved with.
#[derive(Clone)]
pub struct AwsAccess {
    environment: Environment,
    secrets: Arc<dyn SecretReader>,
    sdk: Arc<LazySdk>,
}

impl std::fmt::Debug for AwsAccess {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a Debug impl")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AwsAccess").finish_non_exhaustive()
    }
}

impl AwsAccess {
    /// The real clients: the SDK loads its configuration on first use, so a server with
    /// no S3 bucket that needs it never touches AWS.
    ///
    /// # Arguments
    /// * `environment` - reads a variable by name.
    ///
    /// # Returns
    /// The access.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "builds a struct, no I/O")
    )]
    pub fn aws(environment: Environment) -> Self {
        let sdk = Arc::new(LazySdk::default());
        let secrets = aws_secret_reader(Arc::clone(&sdk));
        Self::new(environment, secrets, sdk)
    }

    /// An access with the given parts (tests pass a mocked secret reader).
    ///
    /// # Arguments
    /// * `environment` - reads a variable by name.
    /// * `secrets` - reads a secret.
    /// * `sdk` - the lazily loaded SDK configuration.
    ///
    /// # Returns
    /// The access.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "builds a struct, no I/O")
    )]
    pub(crate) fn new(
        environment: Environment,
        secrets: Arc<dyn SecretReader>,
        sdk: Arc<LazySdk>,
    ) -> Self {
        Self {
            environment,
            secrets,
            sdk,
        }
    }

    /// The SDK's configuration (the shared chain), loaded on first use.
    ///
    /// # Returns
    /// The configuration.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn sdk(&self) -> &aws_config::SdkConfig {
        self.sdk.get().await
    }

    /// The credentials provider a bucket's S3 client signs with.
    ///
    /// # Arguments
    /// * `reference` - the parsed `credential`.
    /// * `region` - the bucket's region; an assumed role's STS call falls back to it when the
    ///   SDK's own configuration names none.
    ///
    /// # Returns
    /// The provider, or `None` for `default-chain` (the client then uses the SDK
    /// configuration's own).
    ///
    /// # Errors
    /// [`CredentialError`], safe to log: a missing variable (by name), a Secrets Manager
    /// code, or a malformed secret.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn provider(
        &self,
        reference: &CredentialRef,
        region: &aws_config::Region,
    ) -> Result<Option<SharedCredentialsProvider>, CredentialError> {
        match reference {
            CredentialRef::DefaultChain => Ok(None),
            CredentialRef::Env { prefix } => {
                let id = self.variable(&format!("{prefix}_ACCESS_KEY_ID"))?;
                let secret = self.variable(&format!("{prefix}_SECRET_ACCESS_KEY"))?;
                Ok(Some(static_provider(
                    &id,
                    &secret,
                    "okf-mcp-attachments-env",
                )))
            }
            CredentialRef::SecretsManager { arn } => {
                let text = SecretString::from(self.secrets.read(arn).await?);
                // serde's error text can quote the value, so it is dropped here.
                let pair: KeyPairJson =
                    serde_json::from_str(text.expose_secret()).map_err(|_| {
                        CredentialError::Malformed {
                            what: "the secret's value",
                        }
                    })?;
                let id = SecretString::from(pair.access_key_id);
                let secret = SecretString::from(pair.secret_access_key);
                Ok(Some(static_provider(
                    &id,
                    &secret,
                    "okf-mcp-attachments-secret",
                )))
            }
            CredentialRef::AssumeRole { arn, external_id } => {
                let sdk = self.sdk().await;
                let mut builder = AssumeRoleProvider::builder(arn.as_str())
                    .session_name(SESSION_NAME)
                    .configure(sdk);
                if sdk.region().is_none() {
                    builder = builder.region(region.clone());
                }
                if let Some(external_id) = external_id {
                    builder = builder.external_id(external_id.as_str());
                }
                // The provider fetches its credentials lazily, on the first request; `build`
                // only wires it to the default chain.
                Ok(Some(SharedCredentialsProvider::new(builder.build().await)))
            }
        }
    }

    /// One environment variable's value.
    ///
    /// # Errors
    /// [`CredentialError::EnvUnset`] naming the variable, when it is unset or empty.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "reads one variable, no I/O")
    )]
    fn variable(&self, name: &str) -> Result<SecretString, CredentialError> {
        (self.environment)(name)
            .filter(|value| !value.is_empty())
            .map(SecretString::from)
            .ok_or_else(|| CredentialError::EnvUnset {
                variable: name.to_string(),
            })
    }
}

/// A provider that always answers with one key pair.
///
/// # Arguments
/// * `id` - the access key id.
/// * `secret` - the secret access key.
/// * `provider_name` - the name the SDK records for this source.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "builds a value, no I/O")
)]
fn static_provider(
    id: &SecretString,
    secret: &SecretString,
    provider_name: &'static str,
) -> SharedCredentialsProvider {
    SharedCredentialsProvider::new(Credentials::new(
        id.expose_secret(),
        secret.expose_secret(),
        None,
        None,
        provider_name,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use async_trait::async_trait;
    use aws_credential_types::provider::ProvideCredentials;

    use super::*;
    use crate::telemetry::subscriber::capture::Capture;

    const REGION: &str = "us-east-1";
    const SECRET: &str = "sentinel-secret-value-0451";
    const KEY_ID: &str = "sentinel-key-id-0451";

    fn region() -> aws_config::Region {
        aws_config::Region::new(REGION)
    }

    fn environment(pairs: &[(&str, &str)]) -> Environment {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        Arc::new(move |name| map.get(name).cloned())
    }

    /// A secret reader that answers with a fixed text, whatever the ARN.
    struct FixedSecret(Result<String, StoreCredentialError>);

    #[async_trait]
    impl SecretReader for FixedSecret {
        async fn read(&self, _arn: &str) -> Result<String, StoreCredentialError> {
            match &self.0 {
                Ok(text) => Ok(text.clone()),
                Err(StoreCredentialError::Service { service, code }) => {
                    Err(StoreCredentialError::Service {
                        service,
                        code: code.clone(),
                    })
                }
                Err(_) => Err(StoreCredentialError::Malformed { what: "x" }),
            }
        }
    }

    fn access(pairs: &[(&str, &str)], secret: Result<String, StoreCredentialError>) -> AwsAccess {
        AwsAccess::new(
            environment(pairs),
            Arc::new(FixedSecret(secret)),
            Arc::new(LazySdk::default()),
        )
    }

    async fn credentials_of(provider: SharedCredentialsProvider) -> Credentials {
        provider.provide_credentials().await.expect("provides")
    }

    #[test]
    fn assume_role_reference_parses_external_id() {
        let arn = "arn:aws:iam::123456789012:role/attachments";
        assert_eq!(
            CredentialRef::parse(&format!("assume-role:{arn} ext-123")),
            Ok(CredentialRef::AssumeRole {
                arn: arn.to_string(),
                external_id: Some("ext-123".to_string()),
            })
        );
        assert_eq!(
            CredentialRef::parse(&format!("assume-role:{arn}")),
            Ok(CredentialRef::AssumeRole {
                arn: arn.to_string(),
                external_id: None,
            })
        );
        // The Debug text withholds the ARN and the external id.
        let shown = format!(
            "{:?}",
            CredentialRef::parse(&format!("assume-role:{arn} ext-123"))
        );
        assert!(
            !shown.contains("123456789012") && !shown.contains("ext-123"),
            "{shown}"
        );
    }

    #[test]
    fn commas_in_the_role_arn_and_the_external_id_are_kept() {
        let arn = "arn:aws:iam::123456789012:role/team,a/att,achments";
        assert_eq!(
            CredentialRef::parse(&format!("assume-role:{arn}")),
            Ok(CredentialRef::AssumeRole {
                arn: arn.to_string(),
                external_id: None,
            })
        );
        assert_eq!(
            CredentialRef::parse(&format!("assume-role:{arn} ext,1=a+b@c:d/e")),
            Ok(CredentialRef::AssumeRole {
                arn: arn.to_string(),
                external_id: Some("ext,1=a+b@c:d/e".to_string()),
            })
        );
        // The old comma separator is no separator: it reads as part of the ARN.
        assert_eq!(
            CredentialRef::parse("assume-role:arn:aws:iam::123456789012:role/r,ext"),
            Ok(CredentialRef::AssumeRole {
                arn: "arn:aws:iam::123456789012:role/r,ext".to_string(),
                external_id: None,
            })
        );
    }

    #[test]
    fn the_other_reference_forms_parse_and_junk_is_refused() {
        assert_eq!(
            CredentialRef::parse("default-chain"),
            Ok(CredentialRef::DefaultChain)
        );
        assert_eq!(
            CredentialRef::parse("env:ACME_S3"),
            Ok(CredentialRef::Env {
                prefix: "ACME_S3".to_string()
            })
        );
        assert_eq!(
            CredentialRef::parse(
                "secrets-manager:arn:aws:secretsmanager:eu-west-1:123456789012:secret:s3"
            ),
            Ok(CredentialRef::SecretsManager {
                arn: "arn:aws:secretsmanager:eu-west-1:123456789012:secret:s3".to_string()
            })
        );
        for bad in [
            "",
            "env:",
            "env:A-B",
            "env:A B",
            "secrets-manager:not-an-arn",
            "assume-role:",
            "assume-role:arn:aws:iam::123456789012:role/r ",
            "iam:x",
            "default-chain:x",
        ] {
            assert_eq!(
                CredentialRef::parse(bad),
                Err(CredentialError::BadReference),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn env_credential_is_read_from_the_two_variables() {
        let access = access(
            &[
                ("ACME_ACCESS_KEY_ID", KEY_ID),
                ("ACME_SECRET_ACCESS_KEY", SECRET),
            ],
            Err(StoreCredentialError::Malformed { what: "unused" }),
        );
        let provider = access
            .provider(
                &CredentialRef::Env {
                    prefix: "ACME".to_string(),
                },
                &region(),
            )
            .await
            .expect("resolves")
            .expect("a static provider");
        let credentials = credentials_of(provider).await;
        assert_eq!(credentials.access_key_id(), KEY_ID);
        assert_eq!(credentials.secret_access_key(), SECRET);
    }

    #[tokio::test]
    async fn env_credential_missing_variable_is_unavailable_without_values() {
        // Only the key id is set: the error names the missing variable, never a value.
        let access = access(
            &[("ACME_ACCESS_KEY_ID", KEY_ID)],
            Err(StoreCredentialError::Malformed { what: "unused" }),
        );
        let error = access
            .provider(
                &CredentialRef::Env {
                    prefix: "ACME".to_string(),
                },
                &region(),
            )
            .await
            .expect_err("the secret variable is unset");
        assert_eq!(
            error,
            CredentialError::EnvUnset {
                variable: "ACME_SECRET_ACCESS_KEY".to_string()
            }
        );
        let unavailable = AttachmentError::from(error);
        let text = format!("{unavailable} {unavailable:?}");
        assert!(text.contains("ACME_SECRET_ACCESS_KEY"), "{text}");
        assert!(!text.contains(KEY_ID), "{text}");
        assert!(matches!(unavailable, AttachmentError::Unavailable(_)));
    }

    #[tokio::test]
    async fn secrets_manager_credential_is_read_from_json() {
        let json = format!(
            r#"{{"access_key_id": "{KEY_ID}", "secret_access_key": "{SECRET}", "note": "ignored"}}"#
        );
        let access = access(&[], Ok(json));
        let provider = access
            .provider(
                &CredentialRef::SecretsManager {
                    arn: "arn:aws:secretsmanager:eu-west-1:123456789012:secret:s3".to_string(),
                },
                &region(),
            )
            .await
            .expect("resolves")
            .expect("a static provider");
        let credentials = credentials_of(provider).await;
        assert_eq!(credentials.access_key_id(), KEY_ID);
        assert_eq!(credentials.secret_access_key(), SECRET);
    }

    #[tokio::test]
    async fn credentials_never_appear_in_errors_or_logs() {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .with_env_filter("okf_mcp=trace")
            .finish();
        let guard = crate::test_tracing::set_default(subscriber);

        let arn = "arn:aws:secretsmanager:eu-west-1:123456789012:secret:s3";
        let reference = CredentialRef::SecretsManager {
            arn: arn.to_string(),
        };
        let mut errors = Vec::new();
        // A secret that is not the expected JSON, but contains a key-looking value.
        let junk = format!(r#"{{"access_key_id": "{KEY_ID}", "secret_access_key": 17}}"#);
        errors.push(
            access(&[], Ok(junk))
                .provider(&reference, &region())
                .await
                .err(),
        );
        errors.push(
            access(
                &[],
                Err(StoreCredentialError::Service {
                    service: "secrets manager",
                    code: "AccessDeniedException".to_string(),
                }),
            )
            .provider(&reference, &region())
            .await
            .err(),
        );
        errors.push(
            access(&[("ACME_ACCESS_KEY_ID", KEY_ID)], Ok(String::new()))
                .provider(
                    &CredentialRef::Env {
                        prefix: "ACME".to_string(),
                    },
                    &region(),
                )
                .await
                .err(),
        );
        errors.push(CredentialRef::parse(&format!("env:{SECRET}-x")).err());
        // Debug output of the pieces that hold references.
        let debugs = format!(
            "{:?} {:?}",
            access(&[("ACME_SECRET_ACCESS_KEY", SECRET)], Ok(String::new())),
            reference
        );
        drop(guard);

        let mut shown = debugs;
        for error in errors.into_iter().flatten() {
            shown.push_str(&format!(" {error} {error:?}"));
            shown.push_str(&format!(" {}", AttachmentError::from(error)));
        }
        shown.push_str(&capture.text());
        for forbidden in [KEY_ID, SECRET, "123456789012"] {
            assert!(
                !shown.contains(forbidden),
                "{forbidden} leaked into: {shown}"
            );
        }
    }
}
