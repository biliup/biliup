//! Runtime command discovery (`biliup commands`) and self-describing command
//! schema extraction (`biliup schema [command_path...]`) directly from
//! `&clap::Command`, enriched with static safety/auth descriptors and installed
//! plugin commands (Issue #1963, Part 1.4).

use crate::agent::error::{AgentError, AgentResult, ErrorCode};
use crate::agent::protocol::OUTPUT_PROTOCOL_VERSION;
use clap::{Arg, ArgAction, Args, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// CLI arguments for `biliup commands`.
#[derive(Debug, Clone, Default, Args)]
pub struct CommandsListArgs {
    /// Filter commands by top-level domain/command name (e.g. `auth`, `video`, `search`)
    #[arg(long)]
    pub domain: Option<String>,

    /// Show only mutating (write) commands
    #[arg(long, conflicts_with = "read_only_only")]
    pub mutating_only: bool,

    /// Show only read-only commands
    #[arg(long, conflicts_with = "mutating_only")]
    pub read_only_only: bool,

    /// Emit a flat list of leaf command paths instead of a nested tree
    #[arg(long)]
    pub flat: bool,

    /// Exclude dynamically discovered commands from `<config_dir>/plugins/*/plugin.json`
    #[arg(long)]
    pub no_plugins: bool,
}

/// CLI arguments for `biliup schema [command_path...]`.
#[derive(Debug, Clone, Default, Args)]
pub struct SchemaArgs {
    /// Command path segments (e.g. `auth switch` or `video upload`); omit for root schema
    pub command_path: Vec<String>,

    /// Exclude dynamically discovered plugin commands
    #[arg(long)]
    pub no_plugins: bool,
}

/// Static governance, safety, and usage metadata enriching a Clap command node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandDescriptor {
    pub path: String,
    pub auth_required: bool,
    pub permission: String,
    pub mutating: bool,
    pub high_risk: bool,
    pub side_effects: Vec<String>,
    pub examples: Vec<String>,
    pub output_schema: Value,
    pub error_codes: Vec<ErrorCode>,
}

/// Schema description for a single CLI flag or positional argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArgSchema {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<char>,
    pub positional: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub positional_index: Option<usize>,
    pub required: bool,
    pub global: bool,
    pub multiple: bool,
    pub value_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub value_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_values: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub possible_values: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts_with: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

/// Schema description for a Clap argument group (mutual exclusion or required-any sets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArgGroupSchema {
    pub id: String,
    pub args: Vec<String>,
    pub multiple: bool,
    pub required: bool,
}

/// Complete self-describing schema for a CLI command (and its subcommands).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandSchema {
    pub protocol_version: String,
    pub name: String,
    pub path: Vec<String>,
    pub full_command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub source: String,
    pub auth_required: bool,
    pub permission: String,
    pub mutating: bool,
    pub high_risk: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub side_effects: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
    pub output_schema: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_codes: Vec<ErrorCode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<ArgSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<ArgGroupSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subcommands: Vec<CommandSchema>,
}

/// Compact summary row used by `biliup commands`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandSummary {
    pub command: String,
    pub path: Vec<String>,
    pub domain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    pub source: String,
    pub auth_required: bool,
    pub permission: String,
    pub mutating: bool,
    pub high_risk: bool,
}

/// Extracts a full recursive [`CommandSchema`] from a `&clap::Command`.
pub fn extract_command_schema(cmd: &Command, path: &[String]) -> CommandSchema {
    let mut built = cmd.clone();
    built.build();
    extract_built_command_schema(&built, path, "builtin")
}

fn extract_built_command_schema(cmd: &Command, path: &[String], source: &str) -> CommandSchema {
    let name = cmd.get_name().to_string();
    let path_str = path.join(" ");
    let descriptor = resolve_descriptor(&path_str);

    let full_command = if path.is_empty() {
        if name == "biliup-cli" {
            "biliup".to_string()
        } else {
            name.clone()
        }
    } else {
        format!("biliup {path_str}")
    };

    let args: Vec<ArgSchema> = cmd
        .get_arguments()
        .filter(|arg| {
            let id = arg.get_id().as_str();
            id != "help" && id != "version" && !arg.is_hide_set()
        })
        .map(|arg| extract_arg_schema(cmd, arg))
        .collect();

    let groups: Vec<ArgGroupSchema> = cmd
        .get_groups()
        .filter(|g| g.get_args().next().is_some())
        .map(|g| ArgGroupSchema {
            id: g.get_id().as_str().to_string(),
            args: g.get_args().map(|a| a.as_str().to_string()).collect(),
            multiple: g.clone().is_multiple(),
            required: g.is_required_set(),
        })
        .collect();

    let subcommands: Vec<CommandSchema> = cmd
        .get_subcommands()
        .filter(|sub| sub.get_name() != "help" && !sub.is_hide_set())
        .map(|sub| {
            let mut next_path = path.to_vec();
            next_path.push(sub.get_name().to_string());
            extract_built_command_schema(sub, &next_path, source)
        })
        .collect();

    let aliases: Vec<String> = cmd.get_visible_aliases().map(ToOwned::to_owned).collect();

    CommandSchema {
        protocol_version: OUTPUT_PROTOCOL_VERSION.to_string(),
        name,
        path: path.to_vec(),
        full_command,
        about: cmd.get_about().map(ToString::to_string),
        aliases,
        source: source.to_string(),
        auth_required: descriptor.auth_required,
        permission: descriptor.permission,
        mutating: descriptor.mutating,
        high_risk: descriptor.high_risk,
        side_effects: descriptor.side_effects,
        examples: descriptor.examples,
        output_schema: descriptor.output_schema,
        error_codes: descriptor.error_codes,
        args,
        groups,
        subcommands,
    }
}

fn extract_arg_schema(cmd: &Command, arg: &Arg) -> ArgSchema {
    let possible_values: Vec<String> = arg
        .get_possible_values()
        .into_iter()
        .filter(|pv| !pv.is_hide_set())
        .map(|pv| pv.get_name().to_string())
        .collect();

    let default_values: Vec<String> = arg
        .get_default_values()
        .iter()
        .map(|v| v.to_string_lossy().into_owned())
        .collect();

    let value_names: Vec<String> = arg
        .get_value_names()
        .map(|names| names.iter().map(|n| n.as_str().to_string()).collect())
        .unwrap_or_default();

    let conflicts_with: Vec<String> = cmd
        .get_arg_conflicts_with(arg)
        .into_iter()
        .map(|c| c.get_id().as_str().to_string())
        .collect();

    let multiple = matches!(arg.get_action(), ArgAction::Append | ArgAction::Count)
        || arg
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1);

    let value_type = infer_arg_type(arg, &possible_values, &value_names);

    ArgSchema {
        id: arg.get_id().as_str().to_string(),
        name: arg
            .get_long()
            .map(|l| format!("--{l}"))
            .unwrap_or_else(|| arg.get_id().as_str().to_string()),
        long: arg.get_long().map(ToOwned::to_owned),
        short: arg.get_short(),
        positional: arg.is_positional(),
        positional_index: arg.get_index(),
        required: arg.is_required_set(),
        global: arg.is_global_set(),
        multiple,
        value_type,
        value_names,
        default_values,
        possible_values,
        conflicts_with,
        help: arg.get_help().map(ToString::to_string),
    }
}

fn infer_arg_type(arg: &Arg, possible_values: &[String], value_names: &[String]) -> String {
    match arg.get_action() {
        ArgAction::SetTrue | ArgAction::SetFalse => return "boolean".to_string(),
        ArgAction::Count => return "integer".to_string(),
        _ => {}
    }
    if !possible_values.is_empty() {
        return "enum".to_string();
    }
    let parser_type = format!("{:?}", arg.get_value_parser().type_id());
    let _ = parser_type;
    let hint_name = value_names
        .first()
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| arg.get_id().as_str().to_ascii_uppercase());

    if hint_name.contains("FILE")
        || hint_name.contains("DIR")
        || hint_name.contains("PATH")
        || hint_name.contains("COOKIE")
        || hint_name.contains("CONFIG")
    {
        "path".to_string()
    } else if hint_name.contains("DURATION") || hint_name.contains("TIMEOUT") {
        "duration".to_string()
    } else if hint_name.contains("URL") {
        "url".to_string()
    } else if hint_name.contains("PORT")
        || hint_name.contains("PAGE")
        || hint_name.contains("LIMIT")
        || hint_name.contains("TID")
        || hint_name.contains("RPID")
        || hint_name.contains("SIZE")
        || hint_name.contains("UID")
        || hint_name.contains("COUNT")
        || hint_name.contains("DAYS")
    {
        "integer".to_string()
    } else {
        "string".to_string()
    }
}

/// Discovers extension commands declared by installed plugins under
/// `<config_dir>/plugins/*/plugin.json`, respecting `<config_dir>/plugins/state.json`.
pub fn discover_plugin_commands(config_dir: &Path) -> Vec<CommandSchema> {
    let plugins_dir = config_dir.join("plugins");
    let Ok(entries) = std::fs::read_dir(&plugins_dir) else {
        return Vec::new();
    };

    // Load `state.json` written by `PluginManager` (`plugin disable` / `plugin enable`)
    let state_enabled: std::collections::HashMap<String, bool> =
        std::fs::read_to_string(plugins_dir.join("state.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|val| val.get("plugins").and_then(Value::as_object).cloned())
            .map(|map| {
                map.into_iter()
                    .filter_map(|(k, v)| {
                        v.get("enabled").and_then(Value::as_bool).map(|en| (k, en))
                    })
                    .collect()
            })
            .unwrap_or_default();

    let mut discovered = Vec::new();
    let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();

    for plugin_dir in dirs {
        if plugin_dir.join(".disabled").exists() {
            continue;
        }
        let manifest_path = plugin_dir.join("plugin.json");
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if manifest.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let plugin_name = manifest
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                plugin_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_string());
        if state_enabled.get(&plugin_name) == Some(&false) {
            continue;
        }
        let source = format!("plugin:{plugin_name}");
        let plugin_desc = manifest
            .get("description")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let needs_creds = manifest
            .get("permissions")
            .and_then(Value::as_array)
            .is_some_and(|perms| {
                perms
                    .iter()
                    .any(|p| p.as_str() == Some("credentials"))
            });

        let Some(commands) = manifest.get("commands").and_then(Value::as_array) else {
            continue;
        };

        for cmd_val in commands {
            let schema = match cmd_val {
                Value::String(cmd_name) if !cmd_name.trim().is_empty() => {
                    let path = vec!["plugin".to_string(), "run".to_string(), plugin_name.clone(), cmd_name.clone()];
                    CommandSchema {
                        protocol_version: OUTPUT_PROTOCOL_VERSION.to_string(),
                        name: cmd_name.clone(),
                        full_command: format!("biliup {}", path.join(" ")),
                        path,
                        about: plugin_desc.clone(),
                        aliases: Vec::new(),
                        source: source.clone(),
                        auth_required: needs_creds,
                        permission: if needs_creds { "write".into() } else { "read".into() },
                        mutating: false,
                        high_risk: false,
                        side_effects: vec![format!("Executes plugin '{plugin_name}' subprocess")],
                        examples: vec![format!("biliup plugin run {plugin_name} {cmd_name}")],
                        output_schema: json!({"type": "object"}),
                        error_codes: vec![
                            ErrorCode::InvalidArgument,
                            ErrorCode::PermissionDenied,
                            ErrorCode::InternalError,
                        ],
                        args: Vec::new(),
                        groups: Vec::new(),
                        subcommands: Vec::new(),
                    }
                }
                Value::Object(obj) => {
                    let Some(cmd_name) = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    else {
                        continue;
                    };
                    let about = obj
                        .get("about")
                        .or_else(|| obj.get("description"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .or_else(|| plugin_desc.clone());
                    let mutating = obj
                        .get("mutating")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let high_risk = obj
                        .get("high_risk")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let examples: Vec<String> = obj
                        .get("examples")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .unwrap_or_else(|| {
                            vec![format!("biliup plugin run {plugin_name} {cmd_name}")]
                        });
                    let path = vec![
                        "plugin".to_string(),
                        "run".to_string(),
                        plugin_name.clone(),
                        cmd_name.to_string(),
                    ];
                    let args: Vec<ArgSchema> = obj
                        .get("args")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(parse_plugin_arg_schema).collect())
                        .unwrap_or_default();

                    CommandSchema {
                        protocol_version: OUTPUT_PROTOCOL_VERSION.to_string(),
                        name: cmd_name.to_string(),
                        full_command: format!("biliup {}", path.join(" ")),
                        path,
                        about,
                        aliases: Vec::new(),
                        source: source.clone(),
                        auth_required: needs_creds,
                        permission: if mutating { "write".into() } else { "read".into() },
                        mutating,
                        high_risk,
                        side_effects: vec![format!("Executes plugin '{plugin_name}' command '{cmd_name}'")],
                        examples,
                        output_schema: obj
                            .get("output_schema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object"})),
                        error_codes: vec![
                            ErrorCode::InvalidArgument,
                            ErrorCode::PermissionDenied,
                            ErrorCode::InternalError,
                        ],
                        args,
                        groups: Vec::new(),
                        subcommands: Vec::new(),
                    }
                }
                _ => continue,
            };
            discovered.push(schema);
        }
    }

    discovered
}

fn parse_plugin_arg_schema(val: &Value) -> Option<ArgSchema> {
    match val {
        Value::Object(a) => {
            let a_name = a.get("name")?.as_str()?.trim();
            if a_name.is_empty() {
                return None;
            }
            let long = a
                .get("long")
                .and_then(Value::as_str)
                .map(|l| l.trim_start_matches('-').to_string())
                .filter(|l| !l.is_empty());
            let short = a
                .get("short")
                .and_then(Value::as_str)
                .and_then(|s| s.trim_start_matches('-').chars().next());
            Some(ArgSchema {
                id: a_name.to_string(),
                name: long
                    .as_ref()
                    .map(|l| format!("--{l}"))
                    .unwrap_or_else(|| a_name.to_string()),
                positional: long.is_none() && short.is_none(),
                long,
                short,
                positional_index: None,
                required: a.get("required").and_then(Value::as_bool).unwrap_or(false),
                global: false,
                multiple: a.get("multiple").and_then(Value::as_bool).unwrap_or(false),
                value_type: a
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("string")
                    .to_string(),
                value_names: Vec::new(),
                default_values: Vec::new(),
                possible_values: Vec::new(),
                conflicts_with: Vec::new(),
                help: a
                    .get("help")
                    .or_else(|| a.get("description"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            })
        }
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let mut parts = trimmed.split_whitespace();
            let first = parts.next()?;
            if let Some(rest_flag) = first.strip_prefix("--") {
                let (long_raw, inline_val) = match rest_flag.split_once('=') {
                    Some((k, v)) => (k, Some(v)),
                    None => (rest_flag, None),
                };
                if long_raw.is_empty() {
                    return None;
                }
                let val_hint = inline_val.or_else(|| parts.next());
                let (value_type, value_names) = match val_hint {
                    Some(v) => {
                        let clean_v = v.trim_matches(|c| matches!(c, '<' | '>' | '[' | ']'));
                        let upper = clean_v.to_ascii_uppercase();
                        let vtype = if upper.contains("FILE")
                            || upper.contains("DIR")
                            || upper.contains("PATH")
                        {
                            "path"
                        } else if upper.contains("URL") {
                            "url"
                        } else if upper.contains("INT")
                            || upper.contains("NUM")
                            || upper.contains("COUNT")
                            || upper.contains("PORT")
                        {
                            "integer"
                        } else {
                            "string"
                        };
                        (
                            vtype.to_string(),
                            if clean_v.is_empty() {
                                Vec::new()
                            } else {
                                vec![clean_v.to_string()]
                            },
                        )
                    }
                    None => ("boolean".to_string(), Vec::new()),
                };
                Some(ArgSchema {
                    id: long_raw.replace('-', "_"),
                    name: format!("--{long_raw}"),
                    long: Some(long_raw.to_string()),
                    short: None,
                    positional: false,
                    positional_index: None,
                    required: false,
                    global: false,
                    multiple: false,
                    value_type,
                    value_names,
                    default_values: Vec::new(),
                    possible_values: Vec::new(),
                    conflicts_with: Vec::new(),
                    help: None,
                })
            } else {
                let required = !first.starts_with('[');
                let clean = first.trim_matches(|c| matches!(c, '<' | '>' | '[' | ']'));
                if clean.is_empty() {
                    return None;
                }
                Some(ArgSchema {
                    id: clean.replace('-', "_"),
                    name: clean.to_string(),
                    long: None,
                    short: None,
                    positional: true,
                    positional_index: None,
                    required,
                    global: false,
                    multiple: false,
                    value_type: "string".to_string(),
                    value_names: vec![clean.to_string()],
                    default_values: Vec::new(),
                    possible_values: Vec::new(),
                    conflicts_with: Vec::new(),
                    help: None,
                })
            }
        }
        _ => None,
    }
}

/// Runs `biliup commands` and returns structured `(json_data, human_table)`.
pub fn run_commands_list(
    root: &Command,
    args: &CommandsListArgs,
    config_dir: &Path,
) -> AgentResult<(Value, String)> {
    let mut root_schema = extract_command_schema(root, &[]);
    let plugin_commands = if args.no_plugins {
        Vec::new()
    } else {
        discover_plugin_commands(config_dir)
    };
    root_schema.subcommands.extend(plugin_commands);

    let mut flat_items = Vec::new();
    collect_command_summaries(&root_schema.subcommands, args.flat, &mut flat_items);

    flat_items.retain(|item| {
        if let Some(domain) = &args.domain
            && !item.domain.eq_ignore_ascii_case(domain)
            && !item.command.contains(domain)
        {
            return false;
        }
        if args.mutating_only && !item.mutating {
            return false;
        }
        if args.read_only_only && item.mutating {
            return false;
        }
        true
    });

    let mut lines = vec![format!(
        "{:<34} {:<10} {:<6} {:<16} {}",
        "COMMAND", "MODE", "AUTH", "SOURCE", "DESCRIPTION"
    )];
    for item in &flat_items {
        let mode = if item.high_risk {
            "write*"
        } else if item.mutating {
            "write"
        } else {
            "read"
        };
        let auth = if item.auth_required { "yes" } else { "no" };
        let desc = item.about.as_deref().unwrap_or("");
        lines.push(format!(
            "{:<34} {:<10} {:<6} {:<16} {}",
            item.command, mode, auth, item.source, desc
        ));
    }

    let data = json!({
        "protocol_version": OUTPUT_PROTOCOL_VERSION,
        "total": flat_items.len(),
        "items": flat_items,
    });
    Ok((data, lines.join("\n")))
}

fn collect_command_summaries(
    nodes: &[CommandSchema],
    leaf_only: bool,
    out: &mut Vec<CommandSummary>,
) {
    for node in nodes {
        let domain = node
            .path
            .first()
            .cloned()
            .unwrap_or_else(|| node.name.clone());
        if !leaf_only || node.subcommands.is_empty() {
            out.push(CommandSummary {
                command: node.full_command.clone(),
                path: node.path.clone(),
                domain,
                about: node.about.clone(),
                source: node.source.clone(),
                auth_required: node.auth_required,
                permission: node.permission.clone(),
                mutating: node.mutating,
                high_risk: node.high_risk,
            });
        }
        if !node.subcommands.is_empty() {
            collect_command_summaries(&node.subcommands, leaf_only, out);
        }
    }
}

/// Runs `biliup schema [command_path...]` and returns structured `(json_data, human_text)`.
pub fn run_schema(
    root: &Command,
    args: &SchemaArgs,
    config_dir: &Path,
) -> AgentResult<(Value, String)> {
    let mut root_schema = extract_command_schema(root, &[]);
    let plugin_commands = if args.no_plugins {
        Vec::new()
    } else {
        discover_plugin_commands(config_dir)
    };

    let target = if args.command_path.is_empty() {
        root_schema.subcommands.extend(plugin_commands);
        root_schema
    } else if let Some(found) = find_subcommand_schema(&root_schema, &args.command_path) {
        found.clone()
    } else if let Some(plugin_match) = plugin_commands.into_iter().find(|p| {
        p.path == args.command_path
            || (args.command_path.len() == 1 && p.name == args.command_path[0])
    }) {
        plugin_match
    } else {
        return Err(AgentError::not_found(format!(
            "Unknown command path '{}'",
            args.command_path.join(" ")
        ))
        .with_hint("Run `biliup commands` to list all available commands."));
    };

    let human = format_schema_human(&target);
    Ok((serde_json::to_value(&target)?, human))
}

fn find_subcommand_schema<'a>(
    current: &'a CommandSchema,
    segments: &[String],
) -> Option<&'a CommandSchema> {
    let Some((first, rest)) = segments.split_first() else {
        return Some(current);
    };
    let next = current.subcommands.iter().find(|sub| {
        sub.name.eq_ignore_ascii_case(first)
            || sub.aliases.iter().any(|a| a.eq_ignore_ascii_case(first))
    })?;
    find_subcommand_schema(next, rest)
}

fn format_schema_human(schema: &CommandSchema) -> String {
    let mut lines = vec![
        format!("Command: {} (protocol v{})", schema.full_command, schema.protocol_version),
        format!(
            "Source: {} | Permission: {} | Auth: {} | Mutating: {} | High-Risk: {}",
            schema.source,
            schema.permission,
            schema.auth_required,
            schema.mutating,
            schema.high_risk
        ),
    ];
    if let Some(about) = &schema.about {
        lines.push(format!("About: {about}"));
    }
    if !schema.args.is_empty() {
        lines.push("Arguments:".to_string());
        for arg in &schema.args {
            let short = arg
                .short
                .map(|c| format!("-{c}, "))
                .unwrap_or_default();
            let req = if arg.required { " [required]" } else { "" };
            let choices = if arg.possible_values.is_empty() {
                String::new()
            } else {
                format!(" ({})", arg.possible_values.join("|"))
            };
            let help = arg.help.as_deref().unwrap_or("");
            lines.push(format!(
                "  {}{} <{}>{}{}  {}",
                short, arg.name, arg.value_type, choices, req, help
            ));
        }
    }
    if !schema.subcommands.is_empty() {
        lines.push("Subcommands:".to_string());
        for sub in &schema.subcommands {
            lines.push(format!(
                "  {:<20} {}",
                sub.name,
                sub.about.as_deref().unwrap_or("")
            ));
        }
    }
    if !schema.examples.is_empty() {
        lines.push("Examples:".to_string());
        for ex in &schema.examples {
            lines.push(format!("  {ex}"));
        }
    }
    lines.join("\n")
}

/// Returns the static governance descriptor registry for built-in CLI commands.
pub fn builtin_descriptors() -> BTreeMap<&'static str, CommandDescriptor> {
    let entries = vec![
        desc(
            "auth status",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json auth status", "biliup --json auth status --offline"],
            json!({
                "type": "object",
                "properties": {
                    "logged_in": {"type": "boolean"},
                    "status": {"type": "string"},
                    "uid": {"type": ["integer", "null"]},
                    "nickname": {"type": ["string", "null"]}
                }
            }),
            &[ErrorCode::InvalidArgument, ErrorCode::NetworkError],
        ),
        desc(
            "auth list",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json auth list"],
            json!({"type": "object", "properties": {"active": {"type": ["string", "null"]}, "items": {"type": "array"}}}),
            &[ErrorCode::InternalError],
        ),
        desc(
            "auth login",
            false,
            "write",
            true,
            false,
            &["Writes private credential file (0600)", "Updates accounts.json"],
            &["biliup auth login --name main --method qrcode --activate"],
            json!({"type": "object", "properties": {"uid": {"type": "integer"}}}),
            &[
                ErrorCode::InteractionRequired,
                ErrorCode::ReadOnlyMode,
                ErrorCode::NetworkError,
            ],
        ),
        desc(
            "auth switch",
            false,
            "write",
            true,
            false,
            &["Updates active account in accounts.json"],
            &["biliup --json auth switch work"],
            json!({"type": "object", "properties": {"active": {"type": "string"}}}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "auth refresh",
            true,
            "write",
            true,
            false,
            &["Refreshes OAuth/cookie tokens with Bilibili", "Rewrites credential file atomically"],
            &["biliup --json auth refresh"],
            json!({"type": "object", "properties": {"refreshed": {"type": "boolean"}}}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::AuthExpired,
                ErrorCode::ReadOnlyMode,
                ErrorCode::NetworkError,
            ],
        ),
        desc(
            "auth logout",
            false,
            "admin",
            true,
            true,
            &["Deletes stored local credential file", "Removes account from accounts.json"],
            &["biliup --json --dry-run auth logout --name work", "biliup --json --yes auth logout --name work"],
            json!({"type": "object", "properties": {"logged_out": {"type": "boolean"}}}),
            &[
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
                ErrorCode::NotFound,
            ],
        ),
        desc(
            "auth import",
            false,
            "write",
            true,
            false,
            &["Copies validated credential file into <config_dir>/accounts/<name>.json (0600)"],
            &["biliup --json auth import cookies.json --name main --activate"],
            json!({"type": "object", "properties": {"imported": {"type": "boolean"}}}),
            &[ErrorCode::NotFound, ErrorCode::InvalidArgument, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "auth export-meta",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json auth export-meta"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound],
        ),
        desc(
            "context list",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json context list"],
            json!({"type": "object", "properties": {"active": {"type": "string"}, "items": {"type": "array"}}}),
            &[],
        ),
        desc(
            "context show",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json context show"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound],
        ),
        desc(
            "context set",
            false,
            "write",
            true,
            false,
            &["Writes contexts.json"],
            &["biliup context set prod --kind remote --server-url http://127.0.0.1:19159 --activate"],
            json!({"type": "object"}),
            &[ErrorCode::InvalidArgument, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "context use",
            false,
            "write",
            true,
            false,
            &["Updates active context in contexts.json"],
            &["biliup context use prod"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "context delete",
            false,
            "admin",
            true,
            true,
            &["Deletes context entry from contexts.json"],
            &["biliup --dry-run context delete prod", "biliup --yes context delete prod"],
            json!({"type": "object"}),
            &[
                ErrorCode::NotFound,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "commands",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json commands", "biliup commands --domain auth"],
            json!({"type": "object", "properties": {"total": {"type": "integer"}, "items": {"type": "array"}}}),
            &[],
        ),
        desc(
            "schema",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json schema", "biliup --json schema auth switch"],
            json!({"type": "object", "properties": {"protocol_version": {"type": "string"}, "args": {"type": "array"}}}),
            &[ErrorCode::NotFound],
        ),
        desc(
            "doctor",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json doctor", "biliup --json doctor --offline"],
            json!({"type": "object", "properties": {"overall_status": {"type": "string"}, "checks": {"type": "array"}}}),
            &[ErrorCode::InternalError],
        ),
        desc(
            "self version",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json self version"],
            json!({"type": "object", "properties": {"version": {"type": "string"}}}),
            &[],
        ),
        desc(
            "self completions",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup self completions bash", "biliup self completions powershell"],
            json!({"type": "object", "properties": {"shell": {"type": "string"}, "script": {"type": "string"}}}),
            &[ErrorCode::InvalidArgument],
        ),
        desc(
            "self update",
            false,
            "write",
            true,
            false,
            &["Checks GitHub Releases API and provides/applies CLI upgrade unless --check is set"],
            &["biliup --json self update --check"],
            json!({"type": "object", "properties": {"update_available": {"type": "boolean"}}}),
            &[ErrorCode::NetworkError, ErrorCode::Timeout, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "events emit",
            false,
            "write",
            true,
            false,
            &["Appends a structured event record to local <config_dir>/events.jsonl"],
            &["biliup --json events emit comment.created --payload '{\"vid\":\"BV1xx\"}'"],
            json!({"type": "object"}),
            &[ErrorCode::InvalidArgument, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "plugin init",
            false,
            "write",
            true,
            false,
            &["Scaffolds a new plugin directory with plugin.json, entrypoint, SKILL.md, and README.md"],
            &["biliup --json plugin init ./my-plugin --kind command"],
            json!({"type": "object"}),
            &[ErrorCode::InvalidArgument, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "plugin run",
            false,
            "write",
            true,
            false,
            &["Executes an installed plugin entrypoint subprocess in a permission-sandboxed environment"],
            &["biliup --json plugin run my-plugin -- --hello"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::PermissionDenied, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "workflow init",
            false,
            "write",
            true,
            false,
            &["Creates a sample YAML or TOML workflow definition file"],
            &["biliup --json workflow init demo --format yaml"],
            json!({"type": "object"}),
            &[ErrorCode::InvalidArgument, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "config init",
            false,
            "write",
            true,
            false,
            &["Generates a starter biliup configuration file on disk"],
            &["biliup --json --dry-run config init --output config.toml"],
            json!({"type": "object"}),
            &[ErrorCode::Conflict, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "history sync-index",
            true,
            "write",
            true,
            false,
            &["Syncs recent Bilibili watch history into local private JSONL search index"],
            &["biliup --json --dry-run history sync-index --days 30"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::AuthExpired, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "season sort",
            true,
            "write",
            true,
            false,
            &["Reorders episodes in a Bilibili collection section"],
            &["biliup --json --dry-run season sort 12345 --reverse"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::AuthExpired, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "media extract-audio",
            false,
            "write",
            true,
            false,
            &["Extracts audio track from a local media file and writes output file to disk"],
            &["biliup --json --dry-run media extract-audio input.mp4 --output audio.m4a"],
            json!({"type": "object"}),
            &[ErrorCode::InvalidArgument, ErrorCode::NotFound, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "media thumbnail",
            false,
            "write",
            true,
            false,
            &["Extracts a frame thumbnail image from a local video file to disk"],
            &["biliup --json --dry-run media thumbnail input.mp4 --at 00:00:05 --output thumb.jpg"],
            json!({"type": "object"}),
            &[ErrorCode::InvalidArgument, ErrorCode::NotFound, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "record start-once",
            false,
            "write",
            true,
            false,
            &["Immediately records a live stream to local disk without saving to monitored rooms"],
            &["biliup --json --dry-run record start-once https://live.bilibili.com/1"],
            json!({"type": "object"}),
            &[ErrorCode::InvalidArgument, ErrorCode::NetworkError, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "live update-room",
            true,
            "write",
            true,
            false,
            &["Updates your Bilibili live room title, area, or announcement"],
            &["biliup --json --dry-run live update-room --title \"Coding Rust\""],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::AuthExpired, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "dump-flv",
            false,
            "write",
            true,
            false,
            &["Parses a local FLV file and writes metadata JSON alongside it"],
            &["biliup --json --dry-run dump-flv recording.flv"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "video list",
            true,
            "read",
            false,
            false,
            &[],
            &["biliup --json video list --pubed"],
            json!({"type": "object", "properties": {"items": {"type": "array"}, "total": {"type": "integer"}}}),
            &[ErrorCode::AuthRequired, ErrorCode::AuthExpired],
        ),
        desc(
            "video status",
            true,
            "read",
            false,
            false,
            &[],
            &["biliup --json video status BV1xx411c7mD"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::AuthExpired, ErrorCode::NotFound],
        ),
        desc(
            "upload",
            true,
            "write",
            true,
            true,
            &["Uploads video chunks to Bilibili", "Publishes a new archive"],
            &["biliup upload video.mp4 --title \"Demo\" --tid 171"],
            json!({"type": "object", "properties": {"bvid": {"type": "string"}, "aid": {"type": "integer"}}}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::AuthExpired,
                ErrorCode::DuplicateSubmission,
                ErrorCode::RateLimited,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "video upload",
            true,
            "write",
            true,
            true,
            &["Uploads video files and submits a new Bilibili archive"],
            &["biliup --json --dry-run video upload clip.mp4 --title \"Demo\""],
            json!({"type": "object", "properties": {"bvid": {"type": "string"}, "aid": {"type": "integer"}}}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::DuplicateSubmission,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "video delete",
            true,
            "admin",
            true,
            true,
            &["Deletes an archive on Bilibili"],
            &["biliup --json --dry-run video delete BV1xx411c7mD"],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
                ErrorCode::NotFound,
            ],
        ),
        desc(
            "download",
            false,
            "write",
            true,
            false,
            &["Downloads media files to the local workspace"],
            &["biliup download https://www.bilibili.com/video/BV1xx411c7mD -q 1080p"],
            json!({"type": "object"}),
            &[
                ErrorCode::UnsupportedPlatform,
                ErrorCode::NetworkError,
                ErrorCode::ReadOnlyMode,
            ],
        ),
        desc(
            "reply",
            true,
            "write",
            true,
            true,
            &["Posts a public comment reply on Bilibili when `--execute` is set"],
            &["biliup reply BV1xx411c7mD 123456 \"Thanks!\""],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::ConfirmationRequired,
                ErrorCode::RateLimited,
            ],
        ),
        desc(
            "edit",
            true,
            "write",
            true,
            false,
            &["Updates metadata on an existing Bilibili archive"],
            &["biliup edit BV1xx411c7mD --title \"Updated\""],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::NotFound, ErrorCode::ReadOnlyMode],
        ),
        desc(
            "show",
            true,
            "read",
            false,
            false,
            &[],
            &["biliup show BV1xx411c7mD"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::NotFound],
        ),
        desc(
            "list",
            true,
            "read",
            false,
            false,
            &[],
            &["biliup list --pubed"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::AuthExpired],
        ),
        desc(
            "comments",
            true,
            "read",
            false,
            false,
            &[],
            &["biliup comments BV1xx411c7mD"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::NotFound],
        ),
        desc(
            "server",
            false,
            "admin",
            true,
            false,
            &["Starts HTTP Web UI / API server and SQLite migrations"],
            &["biliup server --bind 127.0.0.1 --port 19159"],
            json!({"type": "object"}),
            &[ErrorCode::Conflict, ErrorCode::PermissionDenied],
        ),
        desc(
            "server status",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json server status", "biliup --json server status --url http://127.0.0.1:19159"],
            json!({"type": "object", "properties": {"running": {"type": "boolean"}}}),
            &[ErrorCode::NetworkError, ErrorCode::Timeout],
        ),
        desc(
            "video upload-file",
            true,
            "write",
            true,
            false,
            &["Uploads video chunks to Bilibili CDN and saves resumable checkpoint"],
            &["biliup --json video upload-file clip.mp4 --output manifest.json"],
            json!({"type": "object", "properties": {"videos": {"type": "array"}}}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::NetworkError],
        ),
        desc(
            "video upload-cover",
            true,
            "write",
            true,
            false,
            &["Uploads cover image to Bilibili BFS"],
            &["biliup --json video upload-cover cover.jpg"],
            json!({"type": "object", "properties": {"cover_url": {"type": "string"}}}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::InvalidArgument],
        ),
        desc(
            "video publish",
            true,
            "write",
            true,
            true,
            &["Submits a new Bilibili archive using pre-uploaded video manifest", "Records submission in anti-duplicate ledger"],
            &["biliup --json --dry-run video publish --config video.toml --videos-json manifest.json"],
            json!({"type": "object", "properties": {"bvid": {"type": "string"}, "aid": {"type": "integer"}}}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::DuplicateSubmission,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "video draft publish",
            true,
            "write",
            true,
            true,
            &["Publishes a saved local draft as a Bilibili archive"],
            &["biliup --json --dry-run video draft publish my-draft"],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::NotFound,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "video draft delete",
            false,
            "admin",
            true,
            true,
            &["Deletes a saved local draft file"],
            &["biliup --json --dry-run video draft delete my-draft"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "video visibility",
            true,
            "admin",
            true,
            true,
            &["Changes public/private visibility of a published Bilibili archive"],
            &["biliup --json --dry-run video visibility BV1xx411c7mD --only-self"],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::NotFound,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "video append",
            true,
            "write",
            true,
            true,
            &["Uploads additional parts and appends them to an existing Bilibili archive"],
            &["biliup --json --dry-run video append BV1xx411c7mD part2.mp4"],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::NotFound,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "template delete",
            false,
            "admin",
            true,
            true,
            &["Deletes an upload template from local SQLite or remote server"],
            &["biliup --json --dry-run template delete demo"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "season remove",
            true,
            "admin",
            true,
            true,
            &["Removes an episode from a Bilibili collection section"],
            &["biliup --json --dry-run season remove 176218279"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "user reset-password",
            false,
            "admin",
            true,
            true,
            &["Resets a WebUI admin password in local SQLite and invalidates all active sessions"],
            &["biliup --json --dry-run user reset-password admin"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "watchlater clear-viewed",
            true,
            "admin",
            true,
            true,
            &["Clears all viewed items from the Bilibili Watch-Later queue"],
            &["biliup --json --dry-run watchlater clear-viewed"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "favorite delete",
            true,
            "admin",
            true,
            true,
            &["Deletes a Bilibili favorite folder permanently"],
            &["biliup --json --dry-run favorite delete 123456"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "favorite clean",
            true,
            "admin",
            true,
            true,
            &["Removes invalid/deleted videos from a Bilibili favorite folder"],
            &["biliup --json --dry-run favorite clean 123456"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "comment add",
            true,
            "write",
            true,
            true,
            &["Posts a public top-level comment on a Bilibili video"],
            &["biliup --json --dry-run comment add BV1xx411c7mD \"Great video!\""],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::RateLimited,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "comment reply",
            true,
            "write",
            true,
            true,
            &["Posts a public reply to an existing Bilibili comment"],
            &["biliup --json --dry-run comment reply BV1xx411c7mD 12345 \"Thanks!\""],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::RateLimited,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "comment delete",
            true,
            "admin",
            true,
            true,
            &["Permanently deletes a comment on Bilibili"],
            &["biliup --json --dry-run comment delete BV1xx411c7mD 12345"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "comment top",
            true,
            "write",
            true,
            true,
            &["Pins or unpins a comment on a Bilibili video"],
            &["biliup --json --dry-run comment top BV1xx411c7mD 12345"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "comment draft send",
            true,
            "write",
            true,
            true,
            &["Publishes a locally saved comment reply draft to Bilibili"],
            &["biliup --json --dry-run comment draft send draft_1"],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::NotFound,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "danmaku send",
            true,
            "write",
            true,
            true,
            &["Sends a public danmaku bullet comment to a Bilibili video"],
            &["biliup --json --dry-run danmaku send BV1xx411c7mD \"前方高能\" --at 12.5"],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::RateLimited,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "dynamic post",
            true,
            "write",
            true,
            true,
            &["Publishes a public Bilibili dynamic post (with optional uploaded images)"],
            &["biliup --json --dry-run dynamic post \"新视频已发布！\""],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::RateLimited,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "dynamic repost",
            true,
            "write",
            true,
            true,
            &["Reposts a Bilibili dynamic or video publicly"],
            &["biliup --json --dry-run dynamic repost BV1xx411c7mD \"推荐观看\""],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "dynamic delete",
            true,
            "admin",
            true,
            true,
            &["Permanently deletes a Bilibili dynamic post"],
            &["biliup --json --dry-run dynamic delete 900123456"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "message send",
            true,
            "write",
            true,
            true,
            &["Sends a private direct message to a Bilibili user"],
            &["biliup --json --dry-run message send 12345 \"你好\""],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::RateLimited,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "message ack",
            true,
            "write",
            true,
            false,
            &["Marks a private direct message session as read up to the given sequence number"],
            &["biliup --json --dry-run message ack 12345 --ack-seqno 99"],
            json!({"type": "object"}),
            &[
                ErrorCode::AuthRequired,
                ErrorCode::AuthExpired,
                ErrorCode::ReadOnlyMode,
            ],
        ),
        desc(
            "live start",
            true,
            "admin",
            true,
            true,
            &["Starts your Bilibili live stream broadcast and generates RTMP stream credentials"],
            &["biliup --json --dry-run live start --area-id 235"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "live stop",
            true,
            "admin",
            true,
            true,
            &["Stops your active Bilibili live stream broadcast immediately"],
            &["biliup --json --dry-run live stop"],
            json!({"type": "object"}),
            &[ErrorCode::AuthRequired, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "record remove",
            false,
            "admin",
            true,
            true,
            &["Removes a monitored live streamer from local SQLite or remote server"],
            &["biliup --json --dry-run record remove 1"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "record cleanup",
            false,
            "admin",
            true,
            true,
            &["Deletes expired local recording files on disk to reclaim storage"],
            &["biliup --json --dry-run record cleanup --older-than 30d"],
            json!({"type": "object"}),
            &[ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired, ErrorCode::PermissionDenied],
        ),
        desc(
            "task cancel",
            false,
            "write",
            true,
            true,
            &["Cancels a queued or running VOD/render/auto-clip/upload task"],
            &["biliup --json --dry-run task cancel vod:1"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "config set",
            false,
            "admin",
            true,
            true,
            &["Modifies persisted server or file configuration"],
            &["biliup --json --dry-run config set pool1_size 8"],
            json!({"type": "object"}),
            &[ErrorCode::InvalidArgument, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "workflow run",
            false,
            "write",
            true,
            true,
            &["Executes multi-step CLI automation workflow steps (pauses at approval gates unless --yes)"],
            &["biliup --json --dry-run workflow run demo"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "agent approvals approve",
            false,
            "admin",
            true,
            true,
            &["Marks a queued high-risk draft or workflow approval request as approved"],
            &["biliup --json --dry-run agent approvals approve appr_1"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "plugin install",
            false,
            "admin",
            true,
            true,
            &["Installs an external plugin into <config_dir>/plugins/ and records granted permissions"],
            &["biliup --json --dry-run plugin install ./my-plugin"],
            json!({"type": "object"}),
            &[
                ErrorCode::InvalidArgument,
                ErrorCode::PermissionDenied,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "plugin remove",
            false,
            "admin",
            true,
            true,
            &["Removes an installed plugin directory and state entry"],
            &["biliup --json --dry-run plugin remove my-plugin"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "skill remove",
            false,
            "admin",
            true,
            true,
            &["Deletes installed Agent Skill directories from the target agent directory"],
            &["biliup --json --dry-run skill remove biliup-auth --agent claude"],
            json!({"type": "object"}),
            &[ErrorCode::NotFound, ErrorCode::ReadOnlyMode, ErrorCode::ConfirmationRequired],
        ),
        desc(
            "mcp serve",
            false,
            "read",
            false,
            false,
            &["Serves MCP JSON-RPC 2.0 protocol over stdio (logs routed strictly to stderr)"],
            &["biliup mcp serve --read-only", "biliup mcp serve --domains search,video,analytics"],
            json!({"type": "object"}),
            &[ErrorCode::PermissionDenied, ErrorCode::InternalError],
        ),
        desc(
            "node status",
            false,
            "read",
            false,
            false,
            &[],
            &["biliup --json node status"],
            json!({"type": "object"}),
            &[ErrorCode::UnsupportedPlatform],
        ),
        desc(
            "node join",
            false,
            "admin",
            true,
            true,
            &["Joins this machine to a Fleet controller and writes private data/node.json credentials"],
            &["biliup --json --dry-run node join bfleet_ticket"],
            json!({"type": "object"}),
            &[
                ErrorCode::UnsupportedPlatform,
                ErrorCode::Conflict,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
        desc(
            "node leave",
            false,
            "admin",
            true,
            true,
            &["Notifies Fleet controller to detach this node and deletes local data/node.json"],
            &["biliup --json --dry-run node leave"],
            json!({"type": "object"}),
            &[
                ErrorCode::UnsupportedPlatform,
                ErrorCode::ReadOnlyMode,
                ErrorCode::ConfirmationRequired,
            ],
        ),
    ];

    entries.into_iter().collect()
}

/// Static lookup helper returning descriptor for exact match or semantic inference.
fn resolve_descriptor(path_str: &str) -> CommandDescriptor {
    if let Some(exact) = lookup_builtin_descriptor(path_str) {
        return exact;
    }

    let tokens: Vec<&str> = path_str.split_whitespace().collect();
    let domain = tokens.first().copied().unwrap_or("");
    let verb = tokens.last().copied().unwrap_or("");

    let high_risk = matches!(
        verb,
        "delete"
            | "remove"
            | "logout"
            | "cleanup"
            | "clean"
            | "publish"
            | "upload"
            | "send"
            | "post"
            | "reply"
            | "reset-password"
            | "leave"
            | "stop"
    );
    let mutating = high_risk
        || matches!(
            verb,
            "set"
                | "use"
                | "switch"
                | "add"
                | "create"
                | "update"
                | "edit"
                | "save"
                | "import"
                | "refresh"
                | "renew"
                | "login"
                | "install"
                | "upgrade"
                | "enable"
                | "disable"
                | "pause"
                | "resume"
                | "cancel"
                | "retry"
                | "approve"
                | "reject"
                | "move"
                | "top"
                | "repost"
                | "append"
                | "start"
                | "join"
                | "clip"
                | "remux"
                | "repair"
                | "split"
                | "concat"
                | "mux"
                | "render-danmaku"
                | "emit"
                | "init"
                | "sync-index"
                | "sort"
                | "extract-audio"
                | "thumbnail"
                | "start-once"
                | "update-room"
                | "dump-flv"
                | "ack"
        );

    let auth_required = matches!(
        domain,
        "history"
            | "watchlater"
            | "favorite"
            | "analytics"
            | "message"
            | "season"
            | "upload"
            | "append"
            | "edit"
            | "list"
            | "reply"
    ) || (domain == "video" && (mutating || matches!(verb, "list" | "status")))
        || (domain == "comment" && (mutating || verb == "inbox"))
        || (domain == "dynamic" && (mutating || verb == "feed"))
        || (domain == "live" && (mutating || verb == "following" || verb == "my-room"))
        || (domain == "user" && matches!(verb, "me" | "mutuals"));

    let permission = if high_risk {
        "admin"
    } else if mutating {
        "write"
    } else {
        "read"
    };

    let mut error_codes = vec![ErrorCode::InvalidArgument];
    if auth_required {
        error_codes.push(ErrorCode::AuthRequired);
        error_codes.push(ErrorCode::AuthExpired);
    }
    if mutating {
        error_codes.push(ErrorCode::ReadOnlyMode);
    }
    if high_risk {
        error_codes.push(ErrorCode::ConfirmationRequired);
    }

    CommandDescriptor {
        path: path_str.to_string(),
        auth_required,
        permission: permission.to_string(),
        mutating,
        high_risk,
        side_effects: if mutating {
            vec![format!("Mutates state for '{path_str}'")]
        } else {
            Vec::new()
        },
        examples: if path_str.is_empty() {
            vec!["biliup --json commands".into(), "biliup --json doctor".into()]
        } else {
            vec![format!("biliup --json {path_str}")]
        },
        output_schema: json!({"type": "object"}),
        error_codes,
    }
}

fn lookup_builtin_descriptor(path_str: &str) -> Option<CommandDescriptor> {
    builtin_descriptors().remove(path_str)
}

#[allow(clippy::too_many_arguments)]
fn desc(
    path: &'static str,
    auth_required: bool,
    permission: &str,
    mutating: bool,
    high_risk: bool,
    side_effects: &[&str],
    examples: &[&str],
    output_schema: Value,
    error_codes: &[ErrorCode],
) -> (&'static str, CommandDescriptor) {
    (
        path,
        CommandDescriptor {
            path: path.to_string(),
        auth_required,
        permission: permission.to_string(),
        mutating,
        high_risk,
        side_effects: side_effects.iter().map(|s| (*s).to_string()).collect(),
        examples: examples.iter().map(|s| (*s).to_string()).collect(),
            output_schema,
            error_codes: error_codes.to_vec(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::CommandFactory;

    #[test]
    fn extracts_dynamic_clap_tree_args_enums_defaults_and_conflicts() {
        let cmd = Cli::command();
        let schema = extract_command_schema(&cmd, &[]);
        assert_eq!(schema.protocol_version, OUTPUT_PROTOCOL_VERSION);
        assert!(schema.subcommands.iter().any(|s| s.name == "download"));
        assert!(schema.subcommands.iter().any(|s| s.name == "upload"));

        let download = schema
            .subcommands
            .iter()
            .find(|s| s.name == "download")
            .unwrap();
        let vod_arg = download
            .args
            .iter()
            .find(|a| a.long.as_deref() == Some("vod"))
            .unwrap();
        assert_eq!(vod_arg.value_type, "boolean");
        assert!(vod_arg.conflicts_with.contains(&"live".to_string()));

        let upload = schema
            .subcommands
            .iter()
            .find(|s| s.name == "upload")
            .unwrap();
        assert!(upload.mutating);
        assert!(upload.high_risk);
        let line_arg = upload
            .args
            .iter()
            .find(|a| a.long.as_deref() == Some("line"))
            .unwrap();
        assert_eq!(line_arg.value_type, "enum");
        assert!(line_arg.possible_values.contains(&"bda2".to_string()));

        let limit_arg = upload
            .args
            .iter()
            .find(|a| a.long.as_deref() == Some("limit"))
            .unwrap();
        assert_eq!(limit_arg.default_values, vec!["3".to_string()]);
    }

    #[test]
    fn discovers_plugin_commands_and_serves_commands_and_schema() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("asr-whisper");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&json!({
                "name": "asr-whisper",
                "version": "0.1.0",
                "description": "Local Whisper ASR plugin",
                "kind": "asr",
                "entrypoint": "run.sh",
                "permissions": ["filesystem"],
                "commands": [
                    {
                        "name": "transcribe-local",
                        "about": "Transcribe audio with local Whisper",
                        "mutating": false,
                        "args": [
                            {"name": "input", "required": true, "type": "path"}
                        ]
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let cmd = Cli::command();
        let (list_val, human_table) =
            run_commands_list(&cmd, &CommandsListArgs::default(), dir.path()).unwrap();
        assert!(human_table.contains("plugin:asr-whisper"));
        assert!(list_val["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["source"] == json!("plugin:asr-whisper")));

        let (plugin_schema, _) = run_schema(
            &cmd,
            &SchemaArgs {
                command_path: vec!["transcribe-local".into()],
                no_plugins: false,
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(plugin_schema["source"], json!("plugin:asr-whisper"));
        assert_eq!(plugin_schema["args"][0]["id"], json!("input"));

        let missing = run_schema(
            &cmd,
            &SchemaArgs {
                command_path: vec!["nonexistent".into()],
                no_plugins: false,
            },
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(missing.code, ErrorCode::NotFound);
    }

    #[test]
    fn full_agent_core_subcommands_mount_cleanly_and_expose_schemas() {
        use crate::agent::{
            AuthCmd, ContextCmd, DoctorArgs, GlobalAgentFlags, SelfCmd,
        };
        use clap::{Parser, Subcommand};

        #[derive(Parser)]
        #[command(name = "biliup")]
        struct Wave2PreviewCli {
            #[command(flatten)]
            global: GlobalAgentFlags,
            #[command(subcommand)]
            cmd: Wave2Sub,
        }

        #[derive(Subcommand)]
        enum Wave2Sub {
            Auth(AuthCmd),
            Context(ContextCmd),
            Doctor(DoctorArgs),
            #[command(name = "self")]
            SelfMgmt(SelfCmd),
            Schema(SchemaArgs),
            Commands(CommandsListArgs),
        }

        let cmd = Wave2PreviewCli::command();
        cmd.clone().debug_assert();

        let dir = tempfile::tempdir().unwrap();
        let (logout_schema, _) = run_schema(
            &cmd,
            &SchemaArgs {
                command_path: vec!["auth".into(), "logout".into()],
                no_plugins: true,
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(logout_schema["mutating"], json!(true));
        assert_eq!(logout_schema["high_risk"], json!(true));

        let (mutating_only, _) = run_commands_list(
            &cmd,
            &CommandsListArgs {
                domain: Some("auth".into()),
                mutating_only: true,
                read_only_only: false,
                flat: true,
                no_plugins: true,
            },
            dir.path(),
        )
        .unwrap();
        let items = mutating_only["items"].as_array().unwrap();
        assert!(!items.is_empty());
        assert!(items.iter().all(|i| i["mutating"] == json!(true)));
    }

    #[test]
    fn plugin_discovery_respects_state_json_and_string_args_and_builtin_flags_are_accurate() {
        let dir = tempfile::tempdir().unwrap();
        let enabled_dir = dir.path().join("plugins").join("active-plug");
        let disabled_dir = dir.path().join("plugins").join("muted-plug");
        std::fs::create_dir_all(&enabled_dir).unwrap();
        std::fs::create_dir_all(&disabled_dir).unwrap();

        std::fs::write(
            enabled_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&json!({
                "name": "active-plug",
                "version": "0.1.0",
                "description": "Active plugin with string args",
                "kind": "command",
                "entrypoint": "run.sh",
                "commands": [
                    {
                        "name": "greet",
                        "description": "Say hello",
                        "args": ["--message <text>", "<target>"],
                        "mutating": false
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            disabled_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&json!({
                "name": "muted-plug",
                "version": "0.1.0",
                "description": "Disabled plugin",
                "kind": "command",
                "entrypoint": "run.sh",
                "commands": [
                    { "name": "hidden-cmd", "description": "Should be filtered" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("plugins").join("state.json"),
            serde_json::to_vec_pretty(&json!({
                "plugins": {
                    "active-plug": { "name": "active-plug", "enabled": true },
                    "muted-plug": { "name": "muted-plug", "enabled": false }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let discovered = discover_plugin_commands(dir.path());
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "greet");
        assert_eq!(discovered[0].args.len(), 2);
        assert_eq!(discovered[0].args[0].long.as_deref(), Some("message"));
        assert_eq!(discovered[0].args[0].value_type, "string");
        assert_eq!(discovered[0].args[1].id, "target");
        assert!(discovered[0].args[1].positional);
        assert!(discovered[0].args[1].required);

        // Verify corrected builtin descriptors
        for mutating_cmd in [
            "events emit",
            "plugin init",
            "plugin run",
            "workflow init",
            "config init",
            "history sync-index",
            "season sort",
            "media extract-audio",
            "media thumbnail",
            "record start-once",
            "live update-room",
            "dump-flv",
            "self update",
        ] {
            let d = resolve_descriptor(mutating_cmd);
            assert!(d.mutating, "expected '{mutating_cmd}' to be mutating=true");
        }
        for auth_cmd in ["video list", "video status"] {
            let d = resolve_descriptor(auth_cmd);
            assert!(d.auth_required, "expected '{auth_cmd}' to be auth_required=true");
            assert!(!d.mutating, "expected '{auth_cmd}' to be mutating=false");
        }
    }
}
