//! Editor assistant. Provider calls, planning and commits share the existing editor services.
mod analysis;
mod brand;
mod brand_reference;
pub(crate) mod capture;
pub(crate) mod cards;
mod cleanup;
mod create;
mod downloads;
mod exports;
mod library;
mod motion;
pub(crate) mod plan;
pub(crate) mod planner;
mod research;
pub(crate) mod review;
pub(crate) mod service;
mod shaders;
mod speech;
pub(crate) mod store;
mod subtitles;
pub(crate) mod views;
mod web_search;

use super::{ConnectionPool, Error, invalid, text_model::conversation::Tool};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
struct Turn<'a> {
    project: i64,
    id: &'a str,
    cancel: &'a tokio_util::sync::CancellationToken,
}

pub(super) struct ToolSpec {
    tools: Vec<Tool>,
    validators: BTreeMap<String, jsonschema::Validator>,
}

impl ToolSpec {
    pub(super) fn from_tools_json(raw: &str) -> Self {
        let spec: Value = serde_json::from_str(raw).expect("bundled agent tools");
        Self::from_tools_value(spec)
    }

    pub(super) fn from_tools_value(spec: Value) -> Self {
        let arr = spec["tools"].as_array().expect("agent tools array");
        let mut tools = Vec::with_capacity(arr.len());
        let mut validators = BTreeMap::new();
        for t in arr {
            let name = t["name"].as_str().expect("tool name").to_string();
            let description = t["description"]
                .as_str()
                .expect("tool description")
                .to_string();
            let input_schema = t["inputSchema"].clone();
            validators.insert(
                name.clone(),
                jsonschema::validator_for(&input_schema).expect("valid tool schema"),
            );
            tools.push(Tool {
                name,
                description,
                input_schema,
            });
        }
        Self { tools, validators }
    }

    pub(super) fn from_schemas_json(raw: &str, defs: &[(&str, &str)]) -> Self {
        let spec: Value = serde_json::from_str(raw).expect("bundled agent schemas");
        let schemas = spec["schemas"].as_object().expect("agent schemas object");
        let validators = schemas
            .iter()
            .map(|(name, schema)| {
                (
                    name.clone(),
                    jsonschema::validator_for(schema).expect("valid agent schema"),
                )
            })
            .collect();
        let tools = defs
            .iter()
            .map(|(name, description)| Tool {
                name: (*name).into(),
                description: (*description).into(),
                input_schema: spec["schemas"][*name].clone(),
            })
            .collect();
        Self { tools, validators }
    }

    pub(super) fn tools(&self) -> Vec<Tool> {
        self.tools.clone()
    }

    pub(super) fn first_tool(&self) -> Tool {
        self.tools[0].clone()
    }

    pub(super) fn validate(
        &self,
        name: &str,
        args: &Value,
        unknown_msg: &str,
        invalid_prefix: &str,
    ) -> Result<(), Error> {
        self.validators
            .get(name)
            .ok_or_else(|| invalid(unknown_msg))?
            .validate(args)
            .map_err(|e| invalid(format!("{invalid_prefix}{e}")))
    }
}

pub(super) fn all_tools() -> Vec<Tool> {
    let mut tools = planner::tools();
    tools.extend(plan::tools());
    tools.extend(views::tools());
    tools.extend(analysis::tools());
    tools.extend(speech::tools());
    tools.extend(create::tools());
    tools.extend(brand::tools());
    tools.extend(research::tools());
    tools.extend(capture::tools());
    tools.extend(downloads::tools());
    tools.extend(exports::tools());
    tools.extend(library::tools());
    tools.push(review::tool());
    tools
}

/// Start a `BEGIN IMMEDIATE` transaction after verifying the turn is still running
/// (and optionally that the project revision still matches `expected_revision`).
pub(super) async fn begin_turn_tx<'a>(
    pool: &'a ConnectionPool,
    project: i64,
    turn: &str,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    expected_revision: Option<i64>,
) -> Result<sqlx::Transaction<'a, sqlx::Sqlite>, Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(expected) = expected_revision {
        let current: Option<i64> =
            sqlx::query_scalar("SELECT revision FROM editor_projects WHERE id=?")
                .bind(project)
                .fetch_optional(&mut *tx)
                .await?;
        if current != Some(expected) {
            return Err(Error::Conflict);
        }
    }
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM editor_agent_turns WHERE id=? AND project_id=? AND status='running')",
    )
    .bind(turn)
    .bind(project)
    .fetch_one(&mut *tx)
    .await?;
    if !active || cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err(invalid("助手已停止"));
    }
    Ok(tx)
}
