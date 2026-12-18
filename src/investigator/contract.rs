//! Structural contracts for the runner's ten allowed tools.

use std::sync::LazyLock;

use rmcp::model::{CallToolResult, Tool};
use serde_json::{json, Map, Value};

use crate::mcp::{coordination_shape, COORDINATION_KEY};

use super::{
    error::RunnerError,
    types::{AllowedTool, ToolRequest},
};

pub(crate) const PAYLOAD_CAP: usize = 1_048_576;
pub(crate) const ALLOWED: [AllowedTool; 10] = [
    AllowedTool::Search,
    AllowedTool::GetConcept,
    AllowedTool::History,
    AllowedTool::Claim,
    AllowedTool::Renew,
    AllowedTool::ReadRevision,
    AllowedTool::Submit,
    AllowedTool::Close,
    AllowedTool::GetRun,
    AllowedTool::ListCatalogs,
];

// Captured from OkfServer::tools(), not an invented protocol version/hash.
static CONTRACTS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("contract_tools.json")).expect("checked-in tool contracts")
});

/// Require each allowed tool exactly once and compare structural input/output contracts.
/// Descriptions, schema annotations and local definition names are not identities.
/// Extra server tools are ignored and never become dispatchable.
#[tracing::instrument(level = "debug", skip_all)]
pub fn validate_tools(tools: &[Tool]) -> Result<(), RunnerError> {
    bounded(tools)?;
    for allowed in ALLOWED {
        let mut matches = tools.iter().filter(|t| t.name == allowed.name());
        let actual = matches.next().ok_or(RunnerError::Contract)?;
        if matches.next().is_some() {
            return Err(RunnerError::Contract);
        }
        same_contract(actual, expected(allowed))?;
    }
    Ok(())
}

/// `schema` without its `coordination` property, when that property has exactly the shape the
/// server adds with `[coordination] enabled` (an optional array of strings; its description is
/// not part of the shape). Any other `coordination` shape is left in place, so the comparison
/// that follows refuses it, and so is a `required` entry naming it.
#[tracing::instrument(level = "trace", skip_all)]
fn without_coordination_property(schema: Value) -> Value {
    let mut schema = schema;
    let known = schema
        .pointer(&format!("/properties/{COORDINATION_KEY}"))
        .is_some_and(|property| {
            let mut shape = property.clone();
            if let Some(fields) = shape.as_object_mut() {
                fields.remove("description");
            }
            shape == coordination_shape()
        });
    if known {
        if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            properties.remove(COORDINATION_KEY);
        }
    }
    schema
}

/// `value` without a top-level `coordination` notice array, dropped unread. Runs on a result
/// before it is checked against the output schema. Any other shape under that key is kept, so
/// the check refuses it.
#[tracing::instrument(level = "trace", skip_all)]
fn without_coordination_notice(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        if fields
            .get(COORDINATION_KEY)
            .and_then(Value::as_array)
            .is_some_and(|lines| lines.iter().all(Value::is_string))
        {
            fields.remove(COORDINATION_KEY);
        }
    }
    value
}

/// Compare one live tool with its checked-in contract.
///
/// This is the single definition of what the runner treats as the contract: the
/// tool's name (the caller matches by it) plus its normalized input and output
/// schemas. The server's optional `coordination` output property (present only with
/// `[coordination] enabled`) is accepted and ignored. `title`, `description`, `annotations` and the like are not part of
/// it. `validate_tools` and the contract test both call this function, so the
/// test cannot drift from the runtime check.
///
/// # Arguments
/// * `actual` - the tool as the server lists it.
/// * `expected` - the checked-in contract for the same tool.
///
/// # Errors
/// `RunnerError::Contract` when the names differ, the output schema is missing,
/// or a schema does not normalize to the same value.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn same_contract(actual: &Tool, expected: &Tool) -> Result<(), RunnerError> {
    if actual.name != expected.name {
        return Err(RunnerError::Contract);
    }
    for (actual, expected) in [
        (
            Value::Object((*actual.input_schema).clone()),
            Value::Object((*expected.input_schema).clone()),
        ),
        (
            without_coordination_property(Value::Object(
                (**actual.output_schema.as_ref().ok_or(RunnerError::Contract)?).clone(),
            )),
            Value::Object(
                (**expected
                    .output_schema
                    .as_ref()
                    .ok_or(RunnerError::Contract)?)
                .clone(),
            ),
        ),
    ] {
        if normalize(&actual, &actual, 0)? != normalize(&expected, &expected, 0)? {
            return Err(RunnerError::Contract);
        }
    }
    Ok(())
}

#[tracing::instrument(level = "trace", skip_all)]
fn expected(tool: AllowedTool) -> &'static Tool {
    CONTRACTS
        .iter()
        .find(|t| t.name == tool.name())
        .expect("ten checked-in contracts")
}

/// This is a decoded/serialized size check, not a preallocation memory bound.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn bounded(value: &(impl serde::Serialize + ?Sized)) -> Result<(), RunnerError> {
    if serde_json::to_vec(value)
        .map_err(|_| RunnerError::Contract)?
        .len()
        > PAYLOAD_CAP
    {
        return Err(RunnerError::Contract);
    }
    Ok(())
}

// Only the finite schema dialect emitted by slice 1 is supported. Unknown
// constraints fail closed. Property names are data, not schema keywords.
#[tracing::instrument(level = "trace", skip_all)]
fn normalize(schema: &Value, root: &Value, depth: usize) -> Result<Value, RunnerError> {
    let mut remaining = PAYLOAD_CAP;
    expand(schema, root, depth, &mut remaining)
}

#[tracing::instrument(level = "trace", skip_all)]
fn expand(
    schema: &Value,
    root: &Value,
    depth: usize,
    remaining: &mut usize,
) -> Result<Value, RunnerError> {
    // Charge each visited subtree, including repeated refs, before cloning it.
    // Depth alone does not stop a small DAG from expanding exponentially.
    let size = serde_json::to_vec(schema)
        .map_err(|_| RunnerError::Contract)?
        .len();
    *remaining = remaining.checked_sub(size).ok_or(RunnerError::Contract)?;
    if depth > 64 {
        return Err(RunnerError::Contract);
    }
    if schema.is_boolean() {
        return Ok(schema.clone());
    }
    let fields = schema.as_object().ok_or(RunnerError::Contract)?;
    if let Some(reference) = fields.get("$ref") {
        if fields
            .keys()
            .any(|k| !["$ref", "description", "title", "$comment"].contains(&k.as_str()))
        {
            return Err(RunnerError::Contract);
        }
        let pointer = reference
            .as_str()
            .and_then(|r| r.strip_prefix('#'))
            .filter(|p| p.starts_with('/'))
            .ok_or(RunnerError::Contract)?;
        return expand(
            root.pointer(pointer).ok_or(RunnerError::Contract)?,
            root,
            depth + 1,
            remaining,
        );
    }
    let mut result = Map::new();
    for (key, value) in fields {
        let normalized = match key.as_str() {
            "$defs" | "$schema" | "title" | "description" | "$comment" | "default" => continue,
            "properties" => {
                let mut properties = Map::new();
                for (name, schema) in value.as_object().ok_or(RunnerError::Contract)? {
                    properties.insert(name.clone(), expand(schema, root, depth + 1, remaining)?);
                }
                Value::Object(properties)
            }
            "items" | "additionalProperties" => expand(value, root, depth + 1, remaining)?,
            "anyOf" => Value::Array(
                value
                    .as_array()
                    .ok_or(RunnerError::Contract)?
                    .iter()
                    .map(|s| expand(s, root, depth + 1, remaining))
                    .collect::<Result<_, _>>()?,
            ),
            "required" | "enum" | "type" if value.is_array() => {
                let mut values = value.as_array().ok_or(RunnerError::Contract)?.clone();
                values.sort_by_key(Value::to_string);
                Value::Array(values)
            }
            "type" | "format" | "minimum" | "maximum" => value.clone(),
            _ => return Err(RunnerError::Contract),
        };
        result.insert(key.clone(), normalized);
    }
    Ok(Value::Object(result))
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn arguments(
    request: ToolRequest,
    catalog: &str,
) -> Result<Map<String, Value>, RunnerError> {
    bounded(&request.args)?;
    let mut args = request
        .args
        .as_object()
        .ok_or(RunnerError::Contract)?
        .clone();
    if request.tool == AllowedTool::ListCatalogs {
        // Not a catalog-scoped tool: nothing to inject. The server's schema
        // still applies, and it has no `catalog`, `catalogs` or `changeset`
        // property, so a request that names one fails the check below.
        let root = Value::Object((*expected(request.tool).input_schema).clone());
        let schema = normalize(&root, &root, 0)?;
        check(&Value::Object(args.clone()), &schema, None)?;
        bounded(&args)?;
        return Ok(args);
    }
    let (key, selection) = if request.tool == AllowedTool::Search {
        ("catalogs", json!([catalog]))
    } else {
        ("catalog", json!(catalog))
    };
    if args.get(key).is_some_and(|v| v != &selection) {
        return Err(RunnerError::Contract);
    }
    args.insert(key.into(), selection);
    // Published evidence only; no changeset overlay is a permitted runner input.
    if args.get("changeset").is_some_and(|v| !v.is_null()) {
        return Err(RunnerError::Contract);
    }
    if request.tool == AllowedTool::Submit
        && args
            .get("submission")
            .and_then(|s| s.get("assessment"))
            .and_then(Value::as_str)
            == Some("supported_current")
    {
        return Err(RunnerError::InvalidProposal);
    }
    let root = Value::Object((*expected(request.tool).input_schema).clone());
    let schema = normalize(&root, &root, 0)?;
    check(&Value::Object(args.clone()), &schema, Some(catalog))?;
    bounded(&args)?;
    Ok(args)
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn result(
    tool: AllowedTool,
    response: CallToolResult,
    catalog: &str,
) -> Result<Value, RunnerError> {
    // No text fallback, including error text. isError wins over plausible data.
    if response.is_error == Some(true) {
        // The server's maintenance opt-out (a `Forbidden` whose body says
        // `"maintenance": "off"`, M14 Decision 7) is a skip, not a
        // permission failure. Only those two fixed fields are read.
        let off = response
            .structured_content
            .as_ref()
            .is_some_and(|body| body["error"] == "Forbidden" && body["maintenance"] == "off");
        return Err(if off {
            RunnerError::MaintenanceOff
        } else {
            RunnerError::Permission
        });
    }
    bounded(&response)?;
    let value =
        without_coordination_notice(response.structured_content.ok_or(RunnerError::Contract)?);
    let root = Value::Object(
        (**expected(tool)
            .output_schema
            .as_ref()
            .ok_or(RunnerError::Contract)?)
        .clone(),
    );
    // A directory listing names many catalogs by design (its `catalogs` field
    // is the list itself), so the one-catalog comparison does not apply.
    let bound = (tool != AllowedTool::ListCatalogs).then_some(catalog);
    check(&value, &normalize(&root, &root, 0)?, bound)?;
    Ok(value)
}

// The step-driven collector also accepts offline/fake replies. Validate those
// against the same server DTO schemas as the authenticated transport.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn collection_result(
    tool: AllowedTool,
    value: &Value,
    catalog: &str,
) -> Result<(), RunnerError> {
    if !matches!(
        tool,
        AllowedTool::GetConcept
            | AllowedTool::History
            | AllowedTool::Search
            | AllowedTool::ReadRevision
    ) {
        return Err(RunnerError::Contract);
    }
    bounded(value)?;
    let value = without_coordination_notice(value.clone());
    let root = Value::Object(
        (**expected(tool)
            .output_schema
            .as_ref()
            .ok_or(RunnerError::Contract)?)
        .clone(),
    );
    check(&value, &normalize(&root, &root, 0)?, Some(catalog))
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate: a pure check called per item"
    )
)]
fn matches_type(value: &Value, kind: &str) -> bool {
    match kind {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        _ => false,
    }
}

// Traverse protocol fields only. An unconstrained Value (frontmatter/error data)
// and quoted text are not protocol envelopes, even if they contain "catalog".
#[tracing::instrument(level = "trace", skip_all)]
fn check(value: &Value, schema: &Value, catalog: Option<&str>) -> Result<(), RunnerError> {
    let bad = || RunnerError::Contract;
    if schema == &Value::Bool(true) {
        return Ok(());
    }
    if schema == &Value::Bool(false) {
        return Err(bad());
    }
    if let Some(types) = schema.get("type") {
        let valid = match types {
            Value::String(t) => matches_type(value, t),
            Value::Array(ts) => ts
                .iter()
                .any(|t| t.as_str().is_some_and(|t| matches_type(value, t))),
            _ => false,
        };
        if !valid {
            return Err(bad());
        }
    }
    if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
        if !choices.contains(value) {
            return Err(bad());
        }
    }
    if let Some(choices) = schema.get("anyOf").and_then(Value::as_array) {
        if !choices.iter().any(|s| check(value, s, catalog).is_ok()) {
            return Err(bad());
        }
    }
    if let Some(number) = value.as_f64() {
        if schema
            .get("minimum")
            .and_then(Value::as_f64)
            .is_some_and(|n| number < n)
            || schema
                .get("maximum")
                .and_then(Value::as_f64)
                .is_some_and(|n| number > n)
        {
            return Err(bad());
        }
        match schema.get("format").and_then(Value::as_str) {
            Some("int32") if value.as_i64().is_none_or(|n| i32::try_from(n).is_err()) => {
                return Err(bad())
            }
            Some("uint32") if value.as_u64().is_none_or(|n| u32::try_from(n).is_err()) => {
                return Err(bad())
            }
            Some("uint64" | "uint") if value.as_u64().is_none() => return Err(bad()),
            _ => {}
        }
    }
    if let Some(fields) = value.as_object() {
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for name in required {
                    if !fields.contains_key(name.as_str().ok_or_else(bad)?) {
                        return Err(bad());
                    }
                }
            }
            for (name, child) in fields {
                let field_schema = properties.get(name).ok_or_else(bad)?;
                // `None` is the directory listing, which is bound to no catalog.
                if let Some(catalog) = catalog {
                    if name == "catalog" && child != catalog {
                        return Err(bad());
                    }
                    if name == "catalogs" && child != &json!([catalog]) {
                        return Err(bad());
                    }
                }
                if name == "revision" && child.as_i64().is_none_or(|n| n <= 0) {
                    return Err(bad());
                }
                check(child, field_schema, catalog)?;
            }
        }
    }
    if let (Some(items), Some(item_schema)) = (value.as_array(), schema.get("items")) {
        for item in items {
            check(item, item_schema, catalog)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::OkfServer;

    /// The tools a server built through `OkfServer::new` lists to the runner's key (the
    /// reporting flag shows it every tool), which is where the session's coordination patch to
    /// the output schemas happens (`OkfServer::tools()` is before it).
    async fn served_tools(coordination: bool) -> Vec<Tool> {
        let mut config = crate::config::Config::default();
        config.coordination.enabled = coordination;
        let test = crate::mcp::testing::app_with(&[("pg", &[])], config).await;
        let runner = crate::mcp::testing::principal_with_reporting(
            "runner",
            crate::store::keys::Access::Read,
            &["pg"],
            None,
            true,
        );
        OkfServer::new(std::sync::Arc::clone(&test.app)).listed_tools(Some(runner.as_ref()))
    }

    /// Edits the output schema of `tool` in `tools` with `change`.
    fn edit_output(tools: &[Tool], tool: &str, change: &dyn Fn(&mut Value)) -> Vec<Tool> {
        let mut wire = serde_json::to_value(tools).unwrap();
        let entry = wire
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|t| t["name"] == tool)
            .unwrap();
        change(&mut entry["outputSchema"]);
        serde_json::from_value(wire).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn investigator_contract_accepts_the_coordination_property_only_in_its_shape() {
        let on = served_tools(true).await;
        let off = served_tools(false).await;
        // Tie the server and the runner together: coordination really patched every schema.
        for allowed in ALLOWED {
            let live = on.iter().find(|t| t.name == allowed.name()).unwrap();
            let schema = Value::Object((**live.output_schema.as_ref().unwrap()).clone());
            assert!(
                schema.pointer("/properties/coordination").is_some(),
                "{}",
                allowed.name()
            );
        }
        assert!(validate_tools(&on).is_ok());
        assert!(validate_tools(&off).is_ok());
        for allowed in ALLOWED {
            let name = allowed.name();
            for (label, change) in [
                (
                    "another shape",
                    (&|s: &mut Value| s["properties"]["coordination"] = json!({"type": "string"}))
                        as &dyn Fn(&mut Value),
                ),
                ("array of integers", &|s| {
                    s["properties"]["coordination"] =
                        json!({"type": "array", "items": {"type": "integer"}})
                }),
                ("required", &|s| {
                    let required = s["required"].as_array().cloned().unwrap_or_default();
                    let mut required = required;
                    required.push(json!("coordination"));
                    s["required"] = Value::Array(required);
                }),
                ("another property", &|s| {
                    s["properties"]["__added"] = json!({"type": "string"})
                }),
            ] {
                let changed = edit_output(&on, name, change);
                assert!(validate_tools(&changed).is_err(), "{name} {label}");
            }
        }
    }

    #[test]
    fn investigator_contract_drops_a_coordination_notice_from_results() {
        let notice = json!(["Mention from alice in room general."]);
        let concept = json!({
            "catalog": "pg", "catalog_label": "pg", "path": "/a.md",
            "frontmatter": {}, "lines": 1, "chars": 1, "truncated": false
        });
        let listing = json!({
            "catalogs": [], "selection": [], "write_target": null, "selection_error": null
        });
        for (tool, plain, bound) in [
            (AllowedTool::GetConcept, concept, "pg"),
            (AllowedTool::ListCatalogs, listing, ""),
        ] {
            let with = |extra: Value| {
                let mut value = plain.clone();
                value["coordination"] = extra;
                value
            };
            let kept = result(
                tool,
                CallToolResult::structured(with(notice.clone())),
                bound,
            );
            assert_eq!(kept.unwrap(), plain, "{tool:?}");
            if tool == AllowedTool::GetConcept {
                assert!(collection_result(tool, &with(notice.clone()), bound).is_ok());
            }
            // Not an array of strings: refused as any unknown key is.
            for bad in [json!("text"), json!([1]), json!({"a": "b"})] {
                let wrong = with(bad);
                let response = CallToolResult::structured(wrong.clone());
                assert!(result(tool, response, bound).is_err(), "{tool:?}");
                if tool == AllowedTool::GetConcept {
                    assert!(collection_result(tool, &wrong, bound).is_err());
                }
            }
            let mut extra = plain.clone();
            extra["unexpected"] = json!(["x"]);
            assert!(result(tool, CallToolResult::structured(extra), bound).is_err());
        }
    }

    #[test]
    fn investigator_contract_rejects_missing_or_changed_tools() {
        let tools = OkfServer::tools().list_all();
        assert!(validate_tools(&tools).is_ok());
        assert_eq!(CONTRACTS.len(), ALLOWED.len());
        for allowed in ALLOWED {
            assert_eq!(
                tools
                    .iter()
                    .filter(|tool| tool.name == allowed.name())
                    .count(),
                1
            );
            // Same comparison as the runtime check; a title or annotation
            // change on the server must not fail this test.
            let live = tools.iter().find(|t| t.name == allowed.name()).unwrap();
            assert!(same_contract(live, expected(allowed)).is_ok());
        }
        let mut missing = tools.clone();
        missing.retain(|t| t.name != "maintenance_submit");
        assert!(validate_tools(&missing).is_err());
        let mut changed = tools.clone();
        let renew = changed
            .iter_mut()
            .find(|t| t.name == "maintenance_renew")
            .unwrap();
        std::sync::Arc::make_mut(&mut renew.input_schema)["required"] =
            serde_json::json!(["catalog", "work_id", "idempotency_key"]);
        assert!(validate_tools(&changed).is_err());
    }

    #[test]
    fn investigator_contract_ignores_titles_and_hints_but_not_schemas() {
        let tools = OkfServer::tools().list_all();
        let edit = |tool: &str, change: &dyn Fn(&mut Value)| {
            let mut wire = serde_json::to_value(&tools).unwrap();
            let entry = wire
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|t| t["name"] == tool)
                .unwrap();
            change(entry);
            serde_json::from_value::<Vec<Tool>>(wire).unwrap()
        };
        for allowed in ALLOWED {
            let name = allowed.name();
            // Metadata outside name and schemas: still accepted.
            let relabelled = edit(name, &|t| {
                t["title"] = json!("A different title");
                t["description"] = json!("A different description");
                t["annotations"] = json!({"readOnlyHint": false, "destructiveHint": true});
            });
            assert!(validate_tools(&relabelled).is_ok(), "{name}");
            let live = relabelled.iter().find(|t| t.name == name).unwrap();
            assert!(same_contract(live, expected(allowed)).is_ok(), "{name}");
            // A schema change: rejected, in either schema.
            for schema in ["inputSchema", "outputSchema"] {
                let changed = edit(name, &|t| {
                    t[schema]["properties"]["__added"] = json!({"type": "string"});
                });
                assert!(validate_tools(&changed).is_err(), "{name} {schema}");
                let live = changed.iter().find(|t| t.name == name).unwrap();
                assert!(
                    same_contract(live, expected(allowed)).is_err(),
                    "{name} {schema}"
                );
            }
        }
    }

    #[test]
    fn investigator_contract_mismatch_fixtures_and_refs() {
        let tools = OkfServer::tools().list_all();
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/investigator/contract/mismatches.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let mut wire = serde_json::to_value(&tools).unwrap();
            let tool = wire
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|t| t["name"] == case["tool"])
                .unwrap();
            *tool[case["schema"].as_str().unwrap()]
                .pointer_mut(case["pointer"].as_str().unwrap())
                .unwrap() = case["value"].clone();
            assert!(validate_tools(&serde_json::from_value::<Vec<Tool>>(wire).unwrap()).is_err());
        }
        let mut wire = serde_json::to_value(&tools).unwrap();
        let tool = wire
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|t| t["name"] == "maintenance_renew")
            .unwrap();
        tool["inputSchema"]["$defs"] = serde_json::json!({"Token":{"type":"string"}});
        tool["inputSchema"]["properties"]["token"] = serde_json::json!({"$ref":"#/$defs/Token"});
        assert!(
            validate_tools(&serde_json::from_value::<Vec<Tool>>(wire.clone()).unwrap()).is_ok()
        );
        let tool = wire
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|t| t["name"] == "maintenance_renew")
            .unwrap();
        tool["inputSchema"]["$defs"]["Token"] = serde_json::json!({"$ref":"#/$defs/Token"});
        assert!(validate_tools(&serde_json::from_value::<Vec<Tool>>(wire).unwrap()).is_err());
    }

    #[test]
    fn investigator_contract_tells_a_maintenance_opt_out_from_a_refusal() {
        let refusal = |body: Value| CallToolResult::structured_error(body);
        let off = refusal(
            json!({"error":"Forbidden","catalog":"pg","maintenance":"off",
                                 "message":"forbidden: maintenance is off"}),
        );
        let forbidden = refusal(json!({"error":"Forbidden","message":"no"}));
        // The marker alone, under another kind, is no opt-out.
        let other = refusal(json!({"error":"UnlockRequired","maintenance":"off"}));

        for (response, want) in [
            (off, RunnerError::MaintenanceOff),
            (forbidden, RunnerError::Permission),
            (other, RunnerError::Permission),
        ] {
            assert_eq!(
                result(AllowedTool::Claim, response, "pg").unwrap_err(),
                want
            );
        }
    }

    #[test]
    fn list_catalogs_gets_no_catalog_argument() {
        let args = arguments(
            ToolRequest {
                tool: AllowedTool::ListCatalogs,
                args: json!({"after": "b"}),
            },
            "",
        )
        .unwrap();
        assert_eq!(Value::Object(args), json!({"after": "b"}));
        // Nothing is injected, and no argument may name a catalog or a changeset.
        for bad in [
            json!({"catalog": "pg"}),
            json!({"catalogs": ["pg"]}),
            json!({"changeset": "c"}),
            json!({"after": 3}),
        ] {
            assert!(
                arguments(
                    ToolRequest {
                        tool: AllowedTool::ListCatalogs,
                        args: bad.clone()
                    },
                    "pg"
                )
                .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn list_catalogs_is_read_only_and_its_listing_is_not_one_catalog() {
        let live = OkfServer::tools()
            .list_all()
            .into_iter()
            .find(|t| t.name == "list_catalogs")
            .unwrap();
        assert_eq!(
            live.annotations.as_ref().and_then(|a| a.read_only_hint),
            Some(true)
        );
        // A listing names several catalogs in `catalogs`; the result check
        // must accept it for any bound catalog and still reject bad shapes.
        let listing = json!({
            "catalogs": [
                {"name":"a","display_name":"","label":"a","description":"","files":1,
                 "last_change":null,"suspended":null},
                {"name":"b","display_name":"","label":"b","description":"","files":1,
                 "last_change":null,"suspended":null}
            ],
            "selection": [], "write_target": null, "selection_error": null
        });
        let reply = |value: Value| {
            let mut response = CallToolResult::structured(value);
            response.is_error = Some(false);
            response
        };
        assert!(result(AllowedTool::ListCatalogs, reply(listing.clone()), "").is_ok());
        assert!(result(AllowedTool::ListCatalogs, reply(listing), "pg").is_ok());
        assert!(result(AllowedTool::ListCatalogs, reply(json!({"catalogs": 3})), "").is_err());
    }

    #[test]
    fn investigator_contract_requests_fail_closed_without_panics() {
        // `list_catalogs` takes no required argument, so it is covered by
        // its own test above.
        for tool in ALLOWED
            .into_iter()
            .filter(|t| *t != AllowedTool::ListCatalogs)
        {
            assert!(arguments(
                ToolRequest {
                    tool,
                    args: json!({})
                },
                "pg"
            )
            .is_err());
            assert!(arguments(
                ToolRequest {
                    tool,
                    args: json!(null)
                },
                "pg"
            )
            .is_err());
        }
        let base = json!({"work_id":"w","token":"t","idempotency_key":"i","submission":{
            "outcome":"inconclusive","assessment":"unverifiable","summary":"catalog: other",
            "evidence":[{"pin":{"path":"/x.md","revision":1},"excerpt":"catalog: other"}],"findings":[]
        }});
        assert!(arguments(
            ToolRequest {
                tool: AllowedTool::Submit,
                args: base.clone()
            },
            "pg"
        )
        .is_ok());
        for (pointer, value) in [
            ("/submission/assessment", json!("supported_current")),
            ("/submission/evidence/0/pin/revision", json!(0)),
        ] {
            let mut bad = base.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(arguments(
                ToolRequest {
                    tool: AllowedTool::Submit,
                    args: bad
                },
                "pg"
            )
            .is_err());
        }
        for pointer in [
            "",
            "/submission",
            "/submission/evidence/0",
            "/submission/evidence/0/pin",
        ] {
            for field in ["catalog", "actor", "at"] {
                let mut bad = base.clone();
                bad.pointer_mut(pointer)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .insert(field.into(), json!("foreign"));
                assert!(arguments(
                    ToolRequest {
                        tool: AllowedTool::Submit,
                        args: bad
                    },
                    "pg"
                )
                .is_err());
            }
        }
    }

    #[test]
    fn investigator_contract_ref_expansion_has_a_total_budget() {
        let mut schema =
            json!({"$defs":{}, "type":"object", "properties":{"root":{"$ref":"#/$defs/N14"}}});
        schema["$defs"]["N0"] = json!({"type":"string"});
        for n in 1..=14 {
            let reference = format!("#/$defs/N{}", n - 1);
            schema["$defs"][format!("N{n}")] = json!({"type":"object", "properties":{"left":{"$ref":reference},"right":{"$ref":reference}}});
        }
        assert!(matches!(
            normalize(&schema, &schema, 0),
            Err(RunnerError::Contract)
        ));
    }

    #[test]
    fn investigator_contract_matches_delivered_maintenance_fixture() {
        let delivered: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/maintenance-schemas.json"
        ))
        .unwrap();
        for tool in CONTRACTS
            .iter()
            .filter(|t| t.name.starts_with("maintenance_"))
        {
            for (name, schema) in [
                ("input", Value::Object((*tool.input_schema).clone())),
                (
                    "output",
                    Value::Object((**tool.output_schema.as_ref().unwrap()).clone()),
                ),
            ] {
                let previous = &delivered[tool.name.as_ref()][name];
                assert_eq!(
                    normalize(&schema, &schema, 0).unwrap(),
                    normalize(previous, previous, 0).unwrap()
                );
            }
        }
    }

    /// The investigator reads without a changeset, so a reply never carries
    /// `replayed` or `replay_error` (issue #1124), but a reply that did
    /// must still match the contract: both are optional and typed, and the
    /// check refuses a property the contract does not name.
    #[test]
    fn investigator_replies_may_carry_the_optional_replay_fields() {
        let concept = |extra: Value| {
            let mut reply = json!({
                "catalog": "pg", "catalog_label": "pg", "path": "/a.md",
                "frontmatter": {}, "lines": 1, "chars": 1, "truncated": false
            });
            reply
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            reply
        };
        let search = |extra: Value| {
            let mut hit = json!({
                "catalog": "pg", "catalog_label": "pg", "path": "/a.md",
                "match": "1/1", "title": null, "description": null, "snippet": null,
                "lines": 1, "chars": 1
            });
            hit.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"hits": [hit], "skipped": []})
        };
        for (tool, build) in [
            (AllowedTool::GetConcept, &concept as &dyn Fn(Value) -> Value),
            (AllowedTool::Search, &search),
        ] {
            for extra in [
                json!({}),
                json!({"replayed": true}),
                json!({"replay_error": "Publish cannot replay this entry"}),
            ] {
                assert!(
                    collection_result(tool, &build(extra.clone()), "pg").is_ok(),
                    "{extra}"
                );
            }
            for wrong in [
                json!({"replayed": "yes"}),
                json!({"replay_error": 3}),
                json!({"replays": true}),
            ] {
                assert!(
                    collection_result(tool, &build(wrong.clone()), "pg").is_err(),
                    "{wrong}"
                );
            }
        }
    }

    #[test]
    #[ignore = "explicit fixture capture from actual slice-1 tool router"]
    fn investigator_contract_capture_fixture() {
        let mut tools = OkfServer::tools().list_all();
        tools.retain(|t| {
            [
                "search",
                "get_concept",
                "history",
                "maintenance_claim",
                "maintenance_renew",
                "maintenance_read_revision",
                "maintenance_submit",
                "maintenance_close",
                "maintenance_get_run",
                "list_catalogs",
            ]
            .contains(&t.name.as_ref())
        });
        std::fs::write(
            "src/investigator/contract_tools.json",
            serde_json::to_string_pretty(&tools).unwrap(),
        )
        .unwrap();
    }
}
