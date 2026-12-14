//! Fixed, redacted runner failures. No remote or child error text is retained.

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RunnerError {
    #[error("runner configuration is invalid")]
    Config,
    #[error("runner state is busy")]
    Busy,
    #[error("runner permission denied")]
    Permission,
    /// The catalog's owners turned maintenance off: the server refused the
    /// runner with `Forbidden` and `"maintenance": "off"`. A skip, not a
    /// failure, when it refuses the claim.
    #[error("runner skipped: maintenance is off for this catalog")]
    MaintenanceOff,
    #[error("runner contract is unavailable or invalid")]
    Contract,
    #[error("runner transport failed")]
    Transport,
    #[error("runner lease lost")]
    LeaseLost,
    #[error("runner budget exhausted")]
    Budget,
    #[error("runner evidence is invalid")]
    InvalidEvidence,
    #[error("runner proposal is invalid")]
    InvalidProposal,
    #[error("runner accounting is unknown")]
    UnknownAccounting,
    #[error("runner child process failed")]
    Child,
    #[error("runner journal failed")]
    Journal,
    #[error("runner cancelled")]
    Cancelled,
    /// The provider answered with a non-retryable HTTP failure, a redirect,
    /// or the connection or TLS handshake failed. One item fails.
    #[error("runner provider request failed")]
    ProviderHttp,
    /// The provider kept answering 429 or 5xx after the bounded retries.
    /// Affects every catalog: the loop backs off.
    #[error("runner provider is busy")]
    ProviderBusy,
    /// The provider stopped before finishing (`finish_reason` other than
    /// `stop`, usually `length`). One item fails.
    #[error("runner provider reply was truncated")]
    Truncated,
    /// The reply was over the size cap, not JSON, or had no message content.
    #[error("runner provider reply is invalid")]
    ProviderReply,
    #[error("runner I/O failed")]
    Io,
}

impl RunnerError {
    /// Preflight/configuration failures are 2, lock contention 3, runtime failures 4.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Config | Self::Contract => 2,
            Self::Busy => 3,
            _ => 4,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_failures_are_runtime_failures() {
        for error in [
            RunnerError::ProviderHttp,
            RunnerError::ProviderBusy,
            RunnerError::Truncated,
            RunnerError::ProviderReply,
        ] {
            assert_eq!(error.exit_code(), 4);
            // Display text is fixed and never carries provider text.
            assert!(error.to_string().starts_with("runner "));
        }
    }
}
