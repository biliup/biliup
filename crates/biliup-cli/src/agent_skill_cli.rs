//! `biliup skill …`: manage embedded and plugin-bundled Agent Skills (`SKILL.md`).
//!
//! Built-in skills are compiled into the binary via `include_str!` so single-binary
//! distributions can inspect, install, update, remove, and verify skills completely offline.
//! Plugin-bundled skills are discovered automatically from `<config_dir>/plugins/*/SKILL.md`
//! (and safe relative paths declared in `plugin.json`'s `skills` array).

use crate::server::errors::{AppError, AppResult};
use clap::{Args, CommandFactory, Subcommand, ValueEnum};
use error_stack::{ResultExt, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// Marker file written beside an installed `SKILL.md` so `update` and `remove`
/// only touch skills managed by `biliup skill`.
pub const SKILL_META_FILE: &str = ".biliup-skill-meta.json";
/// Maximum size allowed when reading a plugin-bundled `SKILL.md` or `plugin.json` (1 MiB).
const MAX_PLUGIN_SKILL_BYTES: u64 = 1024 * 1024;

/// Built-in skills embedded at compile time.
const EMBEDDED_SKILLS: &[(&str, &str)] = &[
    ("SKILL.md", include_str!("../../../SKILL.md")),
    (
        "skills/biliup-auth/SKILL.md",
        include_str!("../../../skills/biliup-auth/SKILL.md"),
    ),
    (
        "skills/biliup-search/SKILL.md",
        include_str!("../../../skills/biliup-search/SKILL.md"),
    ),
    (
        "skills/biliup-video/SKILL.md",
        include_str!("../../../skills/biliup-video/SKILL.md"),
    ),
    (
        "skills/biliup-live-record/SKILL.md",
        include_str!("../../../skills/biliup-live-record/SKILL.md"),
    ),
    (
        "skills/biliup-download-media/SKILL.md",
        include_str!("../../../skills/biliup-download-media/SKILL.md"),
    ),
    (
        "skills/biliup-community/SKILL.md",
        include_str!("../../../skills/biliup-community/SKILL.md"),
    ),
    (
        "skills/biliup-analytics/SKILL.md",
        include_str!("../../../skills/biliup-analytics/SKILL.md"),
    ),
    (
        "skills/biliup-automation/SKILL.md",
        include_str!("../../../skills/biliup-automation/SKILL.md"),
    ),
];

#[derive(Args, Debug, Clone)]
pub struct SkillArgs {
    #[command(subcommand)]
    pub action: SkillAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum SkillAction {
    /// List built-in and plugin-bundled Agent Skills
    List,
    /// Show metadata and full Markdown contents of a skill
    Show {
        /// Skill name (e.g. biliup, biliup-video)
        name: String,
    },
    /// Install one or all skills into an Agent skills directory
    Install {
        /// Single skill name to install
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        name: Option<String>,
        /// Install all built-in and plugin-bundled skills
        #[arg(long)]
        all: bool,
        /// Target agent preset directory
        #[arg(long, value_enum, conflicts_with = "target_dir")]
        agent: Option<AgentTarget>,
        /// Explicit target directory for skill installation
        #[arg(long, value_name = "DIR")]
        target_dir: Option<PathBuf>,
        /// Overwrite an existing unmanaged SKILL.md without a version marker
        #[arg(long)]
        force: bool,
    },
    /// Update previously installed biliup-managed skills to the latest version/content
    Update {
        /// Single installed skill name to update (omit or pass --all to update all)
        #[arg(conflicts_with = "all")]
        name: Option<String>,
        /// Update all biliup-managed skills in the target directory
        #[arg(long)]
        all: bool,
        /// Target agent preset directory
        #[arg(long, value_enum, conflicts_with = "target_dir")]
        agent: Option<AgentTarget>,
        /// Explicit target directory containing installed skills
        #[arg(long, value_name = "DIR")]
        target_dir: Option<PathBuf>,
    },
    /// Safely remove installed biliup-managed skills
    Remove {
        /// Single installed skill name to remove
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        name: Option<String>,
        /// Remove all biliup-managed skills in the target directory
        #[arg(long)]
        all: bool,
        /// Target agent preset directory
        #[arg(long, value_enum, conflicts_with = "target_dir")]
        agent: Option<AgentTarget>,
        /// Explicit target directory containing installed skills
        #[arg(long, value_name = "DIR")]
        target_dir: Option<PathBuf>,
        /// Remove even if the directory lacks a biliup skill marker file
        #[arg(long)]
        force: bool,
    },
    /// Verify skill frontmatter and concrete `biliup` command examples against the CLI command tree
    Verify,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentTarget {
    Claude,
    Codex,
    Cursor,
    Gemini,
    Antigravity,
}

impl AgentTarget {
    /// Returns the relative user-home skills directory for each supported AI coding agent.
    pub fn relative_skills_dir(self) -> &'static str {
        match self {
            AgentTarget::Claude => ".claude/skills",
            AgentTarget::Codex => ".codex/skills",
            AgentTarget::Cursor => ".cursor/skills",
            AgentTarget::Gemini => ".gemini/skills",
            AgentTarget::Antigravity => ".gemini/antigravity/skills",
        }
    }

    pub fn resolve_dir(self) -> AppResult<PathBuf> {
        let home = dirs::home_dir()
            .ok_or_else(|| AppError::Custom("cannot determine user home directory".into()))?;
        Ok(home.join(self.relative_skills_dir()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillSource {
    Builtin,
    Plugin,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub version: String,
    pub source: SkillSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_name: Option<String>,
    pub origin_path: String,
    pub sha256: String,
    #[serde(skip_serializing)]
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillInstallMarker {
    pub name: String,
    pub version: String,
    pub source: SkillSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_name: Option<String>,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillActionItem {
    pub name: String,
    pub path: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillVerifyFailure {
    pub skill: String,
    pub command: Vec<String>,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillVerifyReport {
    pub skills_checked: usize,
    pub examples_checked: usize,
    pub valid_examples: usize,
    pub invalid_examples: Vec<SkillVerifyFailure>,
    pub ok: bool,
}

#[derive(Debug, Deserialize)]
struct Frontmatter {
    name: String,
    description: String,
}

#[derive(Debug, Deserialize)]
struct PluginManifestSkills {
    #[serde(default)]
    skills: Vec<String>,
    version: Option<String>,
}

/// Resolves the biliup configuration directory (`$BILIUP_CONFIG_DIR` or `dirs::config_dir()/biliup`).
pub fn default_config_dir() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("BILIUP_CONFIG_DIR")
        && !raw.is_empty()
    {
        return Some(PathBuf::from(raw));
    }
    dirs::config_dir().map(|dir| dir.join("biliup"))
}

/// Standalone CLI entry point using the default config dir and `crate::cli::Cli::command()`.
pub async fn run(args: SkillArgs, json: bool, dry_run: bool) -> AppResult<()> {
    let cmd = crate::cli::Cli::command();
    let (data, text) =
        execute_with_options(args, default_config_dir().as_deref(), Some(&cmd), dry_run)?;
    let mut stdout = std::io::stdout();
    if json {
        let line = serde_json::to_string_pretty(&data)
            .change_context(AppError::Unknown)
            .attach("failed to serialize skill command output")?;
        writeln!(stdout, "{line}").map_err(io_err)?;
    } else {
        write!(stdout, "{text}").map_err(io_err)?;
    }
    Ok(())
}

/// Structured entry point returning `(json_data, human_text)` for integration into
/// the unified `--json` envelope and MCP executor.
pub fn execute_with_options(
    args: SkillArgs,
    config_dir: Option<&Path>,
    root_cmd: Option<&clap::Command>,
    dry_run: bool,
) -> AppResult<(serde_json::Value, String)> {
    let registry = load_all_skills(config_dir)?;
    match args.action {
        SkillAction::List => {
            let items: Vec<serde_json::Value> = registry
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "name": s.name,
                        "description": s.description,
                        "version": s.version,
                        "source": s.source,
                        "plugin_name": s.plugin_name,
                        "origin_path": s.origin_path,
                        "sha256": s.sha256,
                        "size_bytes": s.content.len(),
                    })
                })
                .collect();
            let mut text = String::new();
            for s in &registry {
                let src = match s.plugin_name.as_deref() {
                    Some(p) => format!("plugin:{p}"),
                    None => "builtin".into(),
                };
                text.push_str(&format!(
                    "{:<24} {:<10} {:<18} {}\n",
                    s.name, s.version, src, s.description
                ));
            }
            let data = serde_json::json!({
                "items": items,
                "total": items.len(),
            });
            Ok((data, text))
        }
        SkillAction::Show { name } => {
            validate_skill_name(&name)?;
            let Some(skill) = registry.iter().find(|s| s.name == name) else {
                bail!(AppError::Custom(format!(
                    "skill '{name}' not found; run `biliup skill list` to view available skills"
                )));
            };
            let data = serde_json::json!({
                "name": skill.name,
                "description": skill.description,
                "version": skill.version,
                "source": skill.source,
                "plugin_name": skill.plugin_name,
                "origin_path": skill.origin_path,
                "sha256": skill.sha256,
                "content": skill.content,
            });
            Ok((data, skill.content.clone()))
        }
        SkillAction::Install {
            name,
            all,
            agent,
            target_dir,
            force,
        } => {
            let dest_root = resolve_target_dir(agent, target_dir)?;
            let selected = select_skills(&registry, name.as_deref(), all)?;
            let items = install_skills(&selected, &dest_root, dry_run, force)?;
            let text = format_action_summary("install", &dest_root, dry_run, &items);
            let data = serde_json::json!({
                "action": "install",
                "target_dir": dest_root.display().to_string(),
                "dry_run": dry_run,
                "items": items,
            });
            Ok((data, text))
        }
        SkillAction::Update {
            name,
            all: _,
            agent,
            target_dir,
        } => {
            let dest_root = resolve_target_dir(agent, target_dir)?;
            let items = update_skills(&registry, &dest_root, name.as_deref(), dry_run)?;
            let text = format_action_summary("update", &dest_root, dry_run, &items);
            let data = serde_json::json!({
                "action": "update",
                "target_dir": dest_root.display().to_string(),
                "dry_run": dry_run,
                "items": items,
            });
            Ok((data, text))
        }
        SkillAction::Remove {
            name,
            all,
            agent,
            target_dir,
            force,
        } => {
            let dest_root = resolve_target_dir(agent, target_dir)?;
            let items = remove_skills(&dest_root, name.as_deref(), all, dry_run, force)?;
            let text = format_action_summary("remove", &dest_root, dry_run, &items);
            let data = serde_json::json!({
                "action": "remove",
                "target_dir": dest_root.display().to_string(),
                "dry_run": dry_run,
                "items": items,
            });
            Ok((data, text))
        }
        SkillAction::Verify => {
            let report = match root_cmd {
                Some(cmd) => verify_skills_against_command(&registry, cmd),
                None => verify_skills_syntax(&registry),
            };
            let mut text = format!(
                "Checked {} skills, {} concrete command examples ({} valid, {} invalid)\n",
                report.skills_checked,
                report.examples_checked,
                report.valid_examples,
                report.invalid_examples.len()
            );
            for fail in &report.invalid_examples {
                text.push_str(&format!(
                    "  [FAIL] {}: `{}` -> {}\n",
                    fail.skill,
                    fail.command.join(" "),
                    fail.error
                ));
            }
            let data = serde_json::to_value(&report).change_context(AppError::Unknown)?;
            if !report.ok {
                bail!(AppError::Custom(format!(
                    "skill verification failed: {} invalid command example(s)\n{text}",
                    report.invalid_examples.len()
                )));
            }
            Ok((data, text))
        }
    }
}

/// Loads all compile-time embedded skills and merges non-conflicting plugin-bundled skills.
pub fn load_all_skills(config_dir: Option<&Path>) -> AppResult<Vec<SkillEntry>> {
    let version = env!("CARGO_PKG_VERSION");
    let mut entries = load_embedded_skills_with_version(version)?;
    let builtin_names: HashSet<String> = entries.iter().map(|e| e.name.clone()).collect();
    if let Some(cfg) = config_dir {
        for plugin_skill in discover_plugin_skills_in(cfg) {
            // Built-in skills cannot be shadowed by third-party plugins.
            if builtin_names.contains(&plugin_skill.name) {
                continue;
            }
            if entries.iter().any(|e| e.name == plugin_skill.name) {
                continue;
            }
            entries.push(plugin_skill);
        }
    }
    Ok(entries)
}

pub fn load_embedded_skills_with_version(version: &str) -> AppResult<Vec<SkillEntry>> {
    let mut out = Vec::with_capacity(EMBEDDED_SKILLS.len());
    for (origin_path, content) in EMBEDDED_SKILLS {
        let fm = parse_frontmatter(content)
            .attach_with(|| format!("invalid frontmatter in embedded skill {origin_path}"))?;
        validate_skill_name(&fm.name)?;
        out.push(SkillEntry {
            name: fm.name,
            description: fm.description,
            version: version.to_string(),
            source: SkillSource::Builtin,
            plugin_name: None,
            origin_path: (*origin_path).to_string(),
            sha256: sha256_hex(content.as_bytes()),
            content: (*content).to_string(),
        });
    }
    Ok(out)
}

/// Discovers valid `SKILL.md` files from `<config_dir>/plugins/*/SKILL.md` and safe relative
/// paths listed in `<plugin>/plugin.json`'s `skills` array.
pub fn discover_plugin_skills_in(config_dir: &Path) -> Vec<SkillEntry> {
    let plugins_dir = config_dir.join("plugins");
    let Ok(read_dir) = std::fs::read_dir(&plugins_dir) else {
        return Vec::new();
    };
    let mut plugin_dirs: Vec<PathBuf> = read_dir
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| is_real_directory(p))
        .collect();
    plugin_dirs.sort();

    let mut discovered = Vec::new();
    let mut seen_names = HashSet::new();
    for plugin_dir in plugin_dirs {
        let Some(plugin_name) = plugin_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let mut candidate_rel_paths = vec!["SKILL.md".to_string()];
        let mut plugin_version = "0.0.0".to_string();
        let manifest_path = plugin_dir.join("plugin.json");
        if let Some(raw) = read_file_to_string_bounded(&manifest_path, MAX_PLUGIN_SKILL_BYTES)
            && let Ok(manifest) = serde_json::from_str::<PluginManifestSkills>(&raw)
        {
            if let Some(v) = manifest.version
                && !v.trim().is_empty()
            {
                plugin_version = v.trim().to_string();
            }
            for rel in manifest.skills {
                if !candidate_rel_paths.contains(&rel) {
                    candidate_rel_paths.push(rel);
                }
            }
        }

        let Ok(canon_plugin_dir) = std::fs::canonicalize(&plugin_dir) else {
            continue;
        };
        for rel in candidate_rel_paths {
            let Some(skill_path) = resolve_safe_relative_child(&plugin_dir, &canon_plugin_dir, &rel)
            else {
                continue;
            };
            let Some(content) = read_file_to_string_bounded(&skill_path, MAX_PLUGIN_SKILL_BYTES)
            else {
                continue;
            };
            let Ok(fm) = parse_frontmatter(&content) else {
                continue;
            };
            if validate_skill_name(&fm.name).is_err() || !seen_names.insert(fm.name.clone()) {
                continue;
            }
            discovered.push(SkillEntry {
                name: fm.name,
                description: fm.description,
                version: plugin_version.clone(),
                source: SkillSource::Plugin,
                plugin_name: Some(plugin_name.clone()),
                origin_path: skill_path.display().to_string(),
                sha256: sha256_hex(content.as_bytes()),
                content,
            });
        }
    }
    discovered
}

/// Installs selected skills into `<target_dir>/<skill_name>/SKILL.md` with version marker.
pub fn install_skills(
    skills: &[&SkillEntry],
    target_dir: &Path,
    dry_run: bool,
    force: bool,
) -> AppResult<Vec<SkillActionItem>> {
    validate_target_root(target_dir)?;
    let mut results = Vec::with_capacity(skills.len());
    for skill in skills {
        let dest_dir = safe_skill_dest_dir(target_dir, &skill.name)?;
        let dest_skill_md = dest_dir.join("SKILL.md");
        let dest_meta = dest_dir.join(SKILL_META_FILE);

        if is_symlink(&dest_dir) || is_symlink(&dest_skill_md) || is_symlink(&dest_meta) {
            bail!(AppError::Custom(format!(
                "refusing to write through symlink at {}",
                dest_dir.display()
            )));
        }

        let existing_meta = read_marker(&dest_meta);
        if dest_skill_md.exists() && existing_meta.is_none() && !force {
            results.push(SkillActionItem {
                name: skill.name.clone(),
                path: dest_skill_md.display().to_string(),
                status: "skipped".into(),
                from_version: None,
                to_version: Some(skill.version.clone()),
                reason: Some("unmanaged SKILL.md already exists (pass --force to overwrite)".into()),
            });
            continue;
        }

        if let Some(ref meta) = existing_meta
            && meta.sha256 == skill.sha256
            && meta.version == skill.version
            && dest_skill_md.is_file()
        {
            results.push(SkillActionItem {
                name: skill.name.clone(),
                path: dest_skill_md.display().to_string(),
                status: "up_to_date".into(),
                from_version: Some(meta.version.clone()),
                to_version: Some(skill.version.clone()),
                reason: None,
            });
            continue;
        }

        let from_version = existing_meta.as_ref().map(|m| m.version.clone());
        if !dry_run {
            write_installed_skill(&dest_dir, skill)?;
        }
        results.push(SkillActionItem {
            name: skill.name.clone(),
            path: dest_skill_md.display().to_string(),
            status: if dry_run {
                "would_install".into()
            } else if existing_meta.is_some() {
                "updated".into()
            } else {
                "installed".into()
            },
            from_version,
            to_version: Some(skill.version.clone()),
            reason: None,
        });
    }
    Ok(results)
}

/// Updates previously installed biliup-managed skills in `target_dir`.
pub fn update_skills(
    registry: &[SkillEntry],
    target_dir: &Path,
    only_name: Option<&str>,
    dry_run: bool,
) -> AppResult<Vec<SkillActionItem>> {
    validate_target_root(target_dir)?;
    let by_name: BTreeMap<&str, &SkillEntry> =
        registry.iter().map(|s| (s.name.as_str(), s)).collect();
    let candidate_names = collect_installed_candidate_names(target_dir, only_name)?;
    let mut results = Vec::new();
    for name in candidate_names {
        let dest_dir = safe_skill_dest_dir(target_dir, &name)?;
        let dest_meta = dest_dir.join(SKILL_META_FILE);
        let dest_skill_md = dest_dir.join("SKILL.md");
        if is_symlink(&dest_dir) || is_symlink(&dest_skill_md) || is_symlink(&dest_meta) {
            bail!(AppError::Custom(format!(
                "refusing to update through symlink at {}",
                dest_dir.display()
            )));
        }
        if !dest_dir.exists() {
            if only_name.is_some() {
                bail!(AppError::Custom(format!(
                    "[NOT_FOUND] skill '{name}' is not installed in {}",
                    target_dir.display()
                )));
            }
            continue;
        }
        let Some(meta) = read_marker(&dest_meta) else {
            if only_name.is_some() {
                results.push(SkillActionItem {
                    name,
                    path: dest_dir.display().to_string(),
                    status: "skipped".into(),
                    from_version: None,
                    to_version: None,
                    reason: Some("not managed by biliup skill (missing marker file)".into()),
                });
            }
            continue;
        };
        let Some(latest) = by_name.get(name.as_str()) else {
            results.push(SkillActionItem {
                name,
                path: dest_dir.display().to_string(),
                status: "missing_source".into(),
                from_version: Some(meta.version),
                to_version: None,
                reason: Some("skill no longer exists in built-in or plugin registry".into()),
            });
            continue;
        };
        if meta.version == latest.version && meta.sha256 == latest.sha256 && dest_skill_md.is_file()
        {
            results.push(SkillActionItem {
                name,
                path: dest_skill_md.display().to_string(),
                status: "up_to_date".into(),
                from_version: Some(meta.version),
                to_version: Some(latest.version.clone()),
                reason: None,
            });
            continue;
        }
        if !dry_run {
            write_installed_skill(&dest_dir, latest)?;
        }
        results.push(SkillActionItem {
            name,
            path: dest_skill_md.display().to_string(),
            status: if dry_run {
                "would_update".into()
            } else {
                "updated".into()
            },
            from_version: Some(meta.version),
            to_version: Some(latest.version.clone()),
            reason: None,
        });
    }
    Ok(results)
}

/// Safely removes installed biliup-managed skills from `target_dir`.
pub fn remove_skills(
    target_dir: &Path,
    only_name: Option<&str>,
    all: bool,
    dry_run: bool,
    force: bool,
) -> AppResult<Vec<SkillActionItem>> {
    validate_target_root(target_dir)?;
    let candidate_names = if all {
        collect_installed_candidate_names(target_dir, None)?
    } else if let Some(name) = only_name {
        validate_skill_name(name)?;
        vec![name.to_string()]
    } else {
        bail!(AppError::Custom("specify a skill name or --all".into()));
    };

    let mut results = Vec::new();
    for name in candidate_names {
        let dest_dir = safe_skill_dest_dir(target_dir, &name)?;
        if is_symlink(&dest_dir) {
            bail!(AppError::Custom(format!(
                "refusing to remove symlink at {}",
                dest_dir.display()
            )));
        }
        if !dest_dir.exists() {
            if !all {
                results.push(SkillActionItem {
                    name,
                    path: dest_dir.display().to_string(),
                    status: "not_found".into(),
                    from_version: None,
                    to_version: None,
                    reason: Some("skill directory does not exist".into()),
                });
            }
            continue;
        }
        let dest_meta = dest_dir.join(SKILL_META_FILE);
        let marker = read_marker(&dest_meta);
        if marker.is_none() && !force {
            results.push(SkillActionItem {
                name,
                path: dest_dir.display().to_string(),
                status: "skipped".into(),
                from_version: None,
                to_version: None,
                reason: Some("not managed by biliup skill (pass --force to remove)".into()),
            });
            continue;
        }
        if !dry_run {
            std::fs::remove_dir_all(&dest_dir)
                .change_context(AppError::Unknown)
                .attach_with(|| format!("failed to remove {}", dest_dir.display()))?;
        }
        results.push(SkillActionItem {
            name,
            path: dest_dir.display().to_string(),
            status: if dry_run {
                "would_remove".into()
            } else {
                "removed".into()
            },
            from_version: marker.map(|m| m.version),
            to_version: None,
            reason: None,
        });
    }
    Ok(results)
}

/// Validates every concrete `biliup ...` example extracted from `skills` against `root_cmd`.
pub fn verify_skills_against_command(
    skills: &[SkillEntry],
    root_cmd: &clap::Command,
) -> SkillVerifyReport {
    let mut examples_checked = 0usize;
    let mut valid_examples = 0usize;
    let mut invalid_examples = Vec::new();
    let strict_root = root_cmd.clone().allow_external_subcommands(false);
    for skill in skills {
        let extracted = extract_biliup_command_examples_checked(&skill.content);
        for item in extracted {
            examples_checked += 1;
            let argv = match item {
                Ok(tokens) => tokens,
                Err((raw_line, parse_err)) => {
                    invalid_examples.push(SkillVerifyFailure {
                        skill: skill.name.clone(),
                        command: vec![raw_line],
                        error: parse_err,
                    });
                    continue;
                }
            };
            match strict_root.clone().try_get_matches_from(&argv) {
                Ok(_) => valid_examples += 1,
                Err(err) => {
                    // `--help` / `--version` exit cleanly via DisplayHelp/DisplayVersion.
                    if err.exit_code() == 0 {
                        valid_examples += 1;
                    } else {
                        invalid_examples.push(SkillVerifyFailure {
                            skill: skill.name.clone(),
                            command: argv,
                            error: err
                                .to_string()
                                .lines()
                                .next()
                                .unwrap_or("clap parse error")
                                .to_string(),
                        });
                    }
                }
            }
        }
    }
    SkillVerifyReport {
        skills_checked: skills.len(),
        examples_checked,
        valid_examples,
        ok: invalid_examples.is_empty(),
        invalid_examples,
    }
}

/// Validates frontmatter and tokenizable `biliup` examples when no full `Command` tree is passed.
pub fn verify_skills_syntax(skills: &[SkillEntry]) -> SkillVerifyReport {
    let mut examples_checked = 0usize;
    let mut valid_examples = 0usize;
    let mut invalid_examples = Vec::new();
    for skill in skills {
        for item in extract_biliup_command_examples_checked(&skill.content) {
            examples_checked += 1;
            match item {
                Ok(_) => valid_examples += 1,
                Err((raw_line, parse_err)) => invalid_examples.push(SkillVerifyFailure {
                    skill: skill.name.clone(),
                    command: vec![raw_line],
                    error: parse_err,
                }),
            }
        }
    }
    SkillVerifyReport {
        skills_checked: skills.len(),
        examples_checked,
        valid_examples,
        ok: invalid_examples.is_empty(),
        invalid_examples,
    }
}

/// Extracts concrete `biliup ...` command invocations from fenced shell/bash/text code blocks.
///
/// Lines containing angle-bracket placeholders (`<...>`), ellipses (`...`), shell variables
/// (`$VAR`), or compound shell operators (`|`, `>`, `&&`, `||`, `;`, `$(`, trailing `&`)
/// are skipped so callers receive standalone CLI argv vectors ready for Clap verification.
pub fn extract_biliup_command_examples(markdown: &str) -> Vec<Vec<String>> {
    extract_biliup_command_examples_checked(markdown)
        .into_iter()
        .filter_map(Result::ok)
        .collect()
}

fn extract_biliup_command_examples_checked(
    markdown: &str,
) -> Vec<Result<Vec<String>, (String, String)>> {
    let mut results = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut is_command_block = false;
    let mut pending_line = String::new();

    for raw_line in markdown.lines() {
        let trimmed_start = raw_line.trim_start();
        if !in_fence {
            if let Some((ch, len, info)) = parse_fence_open(trimmed_start) {
                in_fence = true;
                fence_char = ch;
                fence_len = len;
                let lang = info
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                is_command_block = matches!(
                    lang.as_str(),
                    "" | "bash"
                        | "sh"
                        | "shell"
                        | "zsh"
                        | "console"
                        | "powershell"
                        | "ps1"
                        | "text"
                );
                pending_line.clear();
            }
            continue;
        }

        if is_fence_close(trimmed_start, fence_char, fence_len) {
            if is_command_block && !pending_line.trim().is_empty() {
                push_if_concrete_biliup_cmd(&pending_line, &mut results);
            }
            pending_line.clear();
            in_fence = false;
            is_command_block = false;
            continue;
        }

        if !is_command_block {
            continue;
        }

        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            if !pending_line.trim().is_empty() {
                push_if_concrete_biliup_cmd(&pending_line, &mut results);
                pending_line.clear();
            }
            continue;
        }

        if let Some(without_cont) = trimmed.strip_suffix('\\') {
            pending_line.push_str(without_cont);
            pending_line.push(' ');
            continue;
        }

        if !pending_line.is_empty() {
            pending_line.push_str(trimmed);
            push_if_concrete_biliup_cmd(&pending_line, &mut results);
            pending_line.clear();
        } else {
            push_if_concrete_biliup_cmd(trimmed, &mut results);
        }
    }

    if is_command_block && !pending_line.trim().is_empty() {
        push_if_concrete_biliup_cmd(&pending_line, &mut results);
    }

    results
}

fn strip_shell_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_ws = true;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            prev_ws = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            prev_ws = false;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            prev_ws = false;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            prev_ws = false;
            continue;
        }
        if !in_single && !in_double && prev_ws && ch == '#' {
            return line[..idx].trim_end();
        }
        prev_ws = ch.is_whitespace();
    }
    line
}

fn push_if_concrete_biliup_cmd(
    raw: &str,
    out: &mut Vec<Result<Vec<String>, (String, String)>>,
) {
    let mut line = raw.trim();
    if let Some(stripped) = line.strip_prefix("$ ") {
        line = stripped.trim();
    }
    let line = strip_shell_comment(line);
    if line.is_empty() || contains_placeholder_or_shell_op(line) {
        return;
    }
    let starts_with_biliup =
        line == "biliup" || line.starts_with("biliup ") || line.starts_with("biliup\t");
    if !starts_with_biliup {
        return;
    }
    let Some(tokens) = split_shell_words(line) else {
        out.push(Err((
            line.to_string(),
            "unclosed quote or trailing escape in command example".to_string(),
        )));
        return;
    };
    if tokens.first().map(String::as_str) != Some("biliup") {
        return;
    }
    if tokens
        .iter()
        .any(|t| t.contains('<') || t.contains('>') || t.contains("..."))
    {
        return;
    }
    out.push(Ok(tokens));
}

fn contains_placeholder_or_shell_op(line: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let chars: Vec<char> = line.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if in_single {
            continue;
        }
        if ch == '$' || ch == '`' {
            return true;
        }
        if in_double {
            continue;
        }
        if matches!(ch, '|' | ';' | '<' | '>' | '[' | ']') {
            return true;
        }
        if ch == '&' {
            // Reject `&&` and trailing/standalone background `&`.
            let next_is_amp = chars.get(idx + 1) == Some(&'&');
            let prev_is_space = idx == 0 || chars[idx - 1].is_whitespace();
            if next_is_amp || prev_is_space || idx + 1 == chars.len() {
                return true;
            }
        }
    }
    false
}

fn split_shell_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in line.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            has_token = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            has_token = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            has_token = true;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if has_token {
                words.push(std::mem::take(&mut current));
                has_token = false;
            }
            continue;
        }
        current.push(ch);
        has_token = true;
    }

    if escaped || in_single || in_double {
        return None;
    }
    if has_token {
        words.push(current);
    }
    Some(words)
}

fn parse_fence_open(line: &str) -> Option<(char, usize, &str)> {
    let ch = line.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = line.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    let info = line[len * ch.len_utf8()..].trim();
    if ch == '`' && info.contains('`') {
        return None;
    }
    Some((ch, len, info))
}

fn is_fence_close(line: &str, ch: char, min_len: usize) -> bool {
    let len = line.chars().take_while(|&c| c == ch).count();
    len >= min_len && line[len * ch.len_utf8()..].trim().is_empty()
}

fn parse_frontmatter(markdown: &str) -> AppResult<Frontmatter> {
    let normalized = markdown.strip_prefix('\u{feff}').unwrap_or(markdown);
    let rest = normalized
        .strip_prefix("---\r\n")
        .or_else(|| normalized.strip_prefix("---\n"))
        .ok_or_else(|| AppError::Custom("SKILL.md is missing opening YAML frontmatter".into()))?;
    let mut yaml_lines = Vec::new();
    let mut closed = false;
    for line in rest.lines() {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        yaml_lines.push(line);
    }
    if !closed {
        bail!(AppError::Custom(
            "SKILL.md YAML frontmatter is not terminated with ---".into()
        ));
    }
    let yaml_src = yaml_lines.join("\n");
    let fm: Frontmatter = serde_yaml::from_str(&yaml_src)
        .change_context(AppError::Unknown)
        .attach("failed to parse SKILL.md YAML frontmatter")?;
    if fm.name.trim().is_empty() || fm.description.trim().is_empty() {
        bail!(AppError::Custom(
            "SKILL.md frontmatter requires non-empty `name` and `description`".into()
        ));
    }
    Ok(Frontmatter {
        name: fm.name.trim().to_string(),
        description: fm.description.trim().to_string(),
    })
}

/// Strict skill name check to prevent path traversal, Windows reserved device names, and ambiguous filenames.
pub fn validate_skill_name(name: &str) -> AppResult<()> {
    if name.is_empty() || name.len() > 64 {
        bail!(AppError::Custom(format!(
            "invalid skill name '{name}': must be 1-64 characters"
        )));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        bail!(AppError::Custom(format!(
            "invalid skill name '{name}': must start with an ASCII letter or digit"
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!(AppError::Custom(format!(
            "invalid skill name '{name}': only ASCII letters, digits, '-' and '_' are allowed"
        )));
    }
    if is_windows_reserved_device_name(name) {
        bail!(AppError::Custom(format!(
            "invalid skill name '{name}': Windows reserved device names are not allowed"
        )));
    }
    Ok(())
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn read_file_to_string_bounded(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if (buf.len() as u64) > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn validate_target_root(target_dir: &Path) -> AppResult<()> {
    if target_dir.as_os_str().is_empty() {
        bail!(AppError::Custom("target directory must not be empty".into()));
    }
    if target_dir
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!(AppError::Custom(format!(
            "refusing target directory containing '..': {}",
            target_dir.display()
        )));
    }
    Ok(())
}

fn safe_skill_dest_dir(base: &Path, skill_name: &str) -> AppResult<PathBuf> {
    validate_skill_name(skill_name)?;
    let dest = base.join(skill_name);
    if dest.parent() != Some(base) {
        bail!(AppError::Custom(format!(
            "resolved skill destination escapes target directory: {}",
            dest.display()
        )));
    }
    Ok(dest)
}

fn resolve_safe_relative_child(
    plugin_dir: &Path,
    canon_plugin_dir: &Path,
    rel: &str,
) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => normalized.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }
    let candidate = plugin_dir.join(normalized);
    if is_symlink(&candidate) {
        return None;
    }
    let canon_candidate = std::fs::canonicalize(&candidate).ok()?;
    if !canon_candidate.starts_with(canon_plugin_dir) {
        return None;
    }
    Some(candidate)
}

fn resolve_target_dir(agent: Option<AgentTarget>, target_dir: Option<PathBuf>) -> AppResult<PathBuf> {
    if let Some(dir) = target_dir {
        validate_target_root(&dir)?;
        return Ok(dir);
    }
    if let Some(agent) = agent {
        return agent.resolve_dir();
    }
    bail!(AppError::Custom(
        "specify --agent <claude|codex|cursor|gemini|antigravity> or --target-dir <dir>".into()
    ));
}

fn select_skills<'a>(
    registry: &'a [SkillEntry],
    name: Option<&str>,
    all: bool,
) -> AppResult<Vec<&'a SkillEntry>> {
    if all {
        return Ok(registry.iter().collect());
    }
    let Some(name) = name else {
        bail!(AppError::Custom("specify a skill name or --all".into()));
    };
    validate_skill_name(name)?;
    let Some(skill) = registry.iter().find(|s| s.name == name) else {
        bail!(AppError::Custom(format!(
            "skill '{name}' not found; run `biliup skill list` to view available skills"
        )));
    };
    Ok(vec![skill])
}

fn collect_installed_candidate_names(
    target_dir: &Path,
    only_name: Option<&str>,
) -> AppResult<Vec<String>> {
    if let Some(name) = only_name {
        validate_skill_name(name)?;
        return Ok(vec![name.to_string()]);
    }
    if !target_dir.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    let entries = std::fs::read_dir(target_dir)
        .change_context(AppError::Unknown)
        .attach_with(|| format!("failed to read target directory {}", target_dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_real_directory(&path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if validate_skill_name(name).is_ok() {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

fn write_installed_skill(dest_dir: &Path, skill: &SkillEntry) -> AppResult<()> {
    std::fs::create_dir_all(dest_dir)
        .change_context(AppError::Unknown)
        .attach_with(|| format!("failed to create directory {}", dest_dir.display()))?;
    let marker = SkillInstallMarker {
        name: skill.name.clone(),
        version: skill.version.clone(),
        source: skill.source,
        plugin_name: skill.plugin_name.clone(),
        sha256: skill.sha256.clone(),
    };
    let meta_json = serde_json::to_string_pretty(&marker).change_context(AppError::Unknown)?;
    atomic_write(&dest_dir.join("SKILL.md"), skill.content.as_bytes())?;
    atomic_write(&dest_dir.join(SKILL_META_FILE), meta_json.as_bytes())?;
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> AppResult<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .ok_or_else(|| AppError::Custom(format!("path has no parent: {}", path.display())))?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("skill"),
        std::process::id(),
        seq
    );
    let tmp_path = parent.join(tmp_name);
    let mut file = std::fs::File::create(&tmp_path)
        .change_context(AppError::Unknown)
        .attach_with(|| format!("failed to create temp file {}", tmp_path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            err
        })
        .change_context(AppError::Unknown)
        .attach_with(|| format!("failed to write temp file {}", tmp_path.display()))?;
    drop(file);
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        // Windows rename does not always replace existing files directly via std::fs::rename on older paths;
        // remove-and-rename fallback keeps overwrite deterministic after verifying temp write succeeded.
        if path.exists() && std::fs::remove_file(path).is_ok() {
            std::fs::rename(&tmp_path, path)
                .map_err(|e| {
                    let _ = std::fs::remove_file(&tmp_path);
                    e
                })
                .change_context(AppError::Unknown)
                .attach_with(|| format!("failed to finalize {}", path.display()))?;
        } else {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err)
                .change_context(AppError::Unknown)
                .attach_with(|| format!("failed to move temp file to {}", path.display()));
        }
    }
    Ok(())
}

fn read_marker(path: &Path) -> Option<SkillInstallMarker> {
    if is_symlink(path) || !path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn is_real_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn format_action_summary(
    action: &str,
    target_dir: &Path,
    dry_run: bool,
    items: &[SkillActionItem],
) -> String {
    let mut out = format!(
        "{action}{} (target: {})\n",
        if dry_run { " [dry-run]" } else { "" },
        target_dir.display()
    );
    if items.is_empty() {
        out.push_str("  (no skills affected)\n");
        return out;
    }
    for item in items {
        let detail = match (&item.from_version, &item.to_version) {
            (Some(from), Some(to)) if from != to => format!(" ({from} -> {to})"),
            (None, Some(to)) => format!(" ({to})"),
            (Some(from), None) => format!(" ({from})"),
            _ => String::new(),
        };
        let reason = item
            .reason
            .as_deref()
            .map(|r| format!(": {r}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "  [{}] {}{}{}\n",
            item.status, item.name, detail, reason
        ));
    }
    out
}

fn io_err(err: std::io::Error) -> AppError {
    AppError::Custom(format!("I/O error: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Arg, Command};

    fn make_skill(name: &str, version: &str, content: &str) -> SkillEntry {
        SkillEntry {
            name: name.into(),
            description: format!("Desc for {name}"),
            version: version.into(),
            source: SkillSource::Builtin,
            plugin_name: None,
            origin_path: format!("skills/{name}/SKILL.md"),
            sha256: sha256_hex(content.as_bytes()),
            content: content.into(),
        }
    }

    #[test]
    fn embedded_skills_all_parse_with_unique_valid_names() {
        let skills = load_embedded_skills_with_version("1.3.8").unwrap();
        assert_eq!(skills.len(), 9);
        let names: HashSet<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), 9);
        for expected in [
            "biliup",
            "biliup-auth",
            "biliup-search",
            "biliup-video",
            "biliup-live-record",
            "biliup-download-media",
            "biliup-community",
            "biliup-analytics",
            "biliup-automation",
        ] {
            let entry = skills.iter().find(|s| s.name == expected).unwrap();
            assert!(!entry.description.is_empty(), "empty description for {expected}");
            assert_eq!(entry.source, SkillSource::Builtin);
            assert_eq!(entry.sha256.len(), 64);
        }
    }

    #[test]
    fn root_skill_preserves_install_script_assets() {
        let skills = load_embedded_skills_with_version("1.3.8").unwrap();
        let root = skills.iter().find(|s| s.name == "biliup").unwrap();
        assert!(root.content.contains("render-tools"));
        assert!(root.content.contains("THIRD-PARTY-NOTICES.txt"));
        for domain in [
            "skills/biliup-auth/SKILL.md",
            "skills/biliup-search/SKILL.md",
            "skills/biliup-video/SKILL.md",
            "skills/biliup-live-record/SKILL.md",
            "skills/biliup-download-media/SKILL.md",
            "skills/biliup-community/SKILL.md",
            "skills/biliup-analytics/SKILL.md",
            "skills/biliup-automation/SKILL.md",
        ] {
            assert!(root.content.contains(domain), "missing link to {domain}");
        }
    }

    #[test]
    fn frontmatter_parser_rejects_missing_or_incomplete_headers() {
        assert!(parse_frontmatter("# No header\n").is_err());
        assert!(parse_frontmatter("---\nname: demo\ndescription: hi\n").is_err());
        assert!(parse_frontmatter("---\nname: demo\ndescription: \"   \"\n---\n").is_err());
        let fm = parse_frontmatter("\u{feff}---\r\nname: demo\r\ndescription: Hello world\r\n---\r\nBody").unwrap();
        assert_eq!(fm.name, "demo");
        assert_eq!(fm.description, "Hello world");
    }

    #[test]
    fn validate_skill_name_blocks_path_traversal_and_bad_chars() {
        for valid in ["biliup", "biliup-auth", "my_plugin_2", "a1"] {
            assert!(validate_skill_name(valid).is_ok(), "rejected valid {valid}");
        }
        for bad in [
            "",
            "../evil",
            "a/b",
            "a\\b",
            ".hidden",
            "-flag",
            "foo bar",
            "foo.bar",
            "foo\0bar",
            "CON",
            "con",
            "PRN",
            "AUX",
            "NUL",
            "COM1",
            "com9",
            "LPT1",
            "lpt9",
        ] {
            assert!(validate_skill_name(bad).is_err(), "accepted invalid {bad}");
        }
        assert!(validate_skill_name(&"a".repeat(65)).is_err());
    }

    #[test]
    fn agent_target_presets_map_to_expected_directories() {
        assert_eq!(AgentTarget::Claude.relative_skills_dir(), ".claude/skills");
        assert_eq!(AgentTarget::Codex.relative_skills_dir(), ".codex/skills");
        assert_eq!(AgentTarget::Cursor.relative_skills_dir(), ".cursor/skills");
        assert_eq!(AgentTarget::Gemini.relative_skills_dir(), ".gemini/skills");
        assert_eq!(
            AgentTarget::Antigravity.relative_skills_dir(),
            ".gemini/antigravity/skills"
        );
    }

    #[test]
    fn install_respects_dry_run_and_writes_marker_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("skills");
        let s = make_skill("biliup-auth", "1.3.8", "---\nname: biliup-auth\ndescription: auth\n---\n");

        let dry = install_skills(&[&s], &target, true, false).unwrap();
        assert_eq!(dry[0].status, "would_install");
        assert!(!target.join("biliup-auth").exists());

        let real = install_skills(&[&s], &target, false, false).unwrap();
        assert_eq!(real[0].status, "installed");
        let md = target.join("biliup-auth/SKILL.md");
        let meta = target.join("biliup-auth").join(SKILL_META_FILE);
        assert!(md.is_file());
        assert_eq!(std::fs::read_to_string(&md).unwrap(), s.content);
        let parsed = read_marker(&meta).unwrap();
        assert_eq!(parsed.version, "1.3.8");
        assert_eq!(parsed.sha256, s.sha256);

        let again = install_skills(&[&s], &target, false, false).unwrap();
        assert_eq!(again[0].status, "up_to_date");
    }

    #[test]
    fn install_refuses_to_clobber_unmanaged_skill_without_force() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("biliup-search");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let md = skill_dir.join("SKILL.md");
        std::fs::write(&md, "custom user skill").unwrap();

        let s = make_skill("biliup-search", "1.3.8", "---\nname: biliup-search\ndescription: search\n---\n");
        let skipped = install_skills(&[&s], tmp.path(), false, false).unwrap();
        assert_eq!(skipped[0].status, "skipped");
        assert_eq!(std::fs::read_to_string(&md).unwrap(), "custom user skill");

        let forced = install_skills(&[&s], tmp.path(), false, true).unwrap();
        assert_eq!(forced[0].status, "installed");
        assert_eq!(std::fs::read_to_string(&md).unwrap(), s.content);
    }

    #[test]
    fn update_upgrades_changed_version_or_content_and_reports_missing_source() {
        let tmp = tempfile::tempdir().unwrap();
        let v1 = make_skill("biliup-video", "1.0.0", "---\nname: biliup-video\ndescription: v1\n---\n");
        let orphan = make_skill("plugin-old", "0.1.0", "---\nname: plugin-old\ndescription: old\n---\n");
        install_skills(&[&v1, &orphan], tmp.path(), false, false).unwrap();

        let v2 = make_skill("biliup-video", "1.1.0", "---\nname: biliup-video\ndescription: v2\n---\n");
        let dry = update_skills(std::slice::from_ref(&v2), tmp.path(), None, true).unwrap();
        assert!(dry.iter().any(|i| i.name == "biliup-video" && i.status == "would_update"));
        assert!(dry.iter().any(|i| i.name == "plugin-old" && i.status == "missing_source"));
        assert_eq!(read_marker(&tmp.path().join("biliup-video").join(SKILL_META_FILE)).unwrap().version, "1.0.0");

        let applied = update_skills(std::slice::from_ref(&v2), tmp.path(), None, false).unwrap();
        assert!(applied.iter().any(|i| i.name == "biliup-video" && i.status == "updated" && i.from_version.as_deref() == Some("1.0.0") && i.to_version.as_deref() == Some("1.1.0")));
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("biliup-video/SKILL.md")).unwrap(),
            v2.content
        );

        let same_ver_new_body = make_skill("biliup-video", "1.1.0", "---\nname: biliup-video\ndescription: v2-patched\n---\n");
        let patched = update_skills(&[same_ver_new_body], tmp.path(), Some("biliup-video"), false).unwrap();
        assert_eq!(patched[0].status, "updated");
    }

    #[test]
    fn remove_protects_unmanaged_dirs_and_supports_dry_run_and_all() {
        let tmp = tempfile::tempdir().unwrap();
        let managed = make_skill("biliup-analytics", "1.3.8", "---\nname: biliup-analytics\ndescription: a\n---\n");
        install_skills(&[&managed], tmp.path(), false, false).unwrap();

        let unmanaged_dir = tmp.path().join("my-custom-skill");
        std::fs::create_dir_all(&unmanaged_dir).unwrap();
        std::fs::write(unmanaged_dir.join("SKILL.md"), "keep me").unwrap();

        let dry = remove_skills(tmp.path(), None, true, true, false).unwrap();
        assert!(dry.iter().any(|i| i.name == "biliup-analytics" && i.status == "would_remove"));
        assert!(dry.iter().any(|i| i.name == "my-custom-skill" && i.status == "skipped"));
        assert!(tmp.path().join("biliup-analytics").exists());

        let removed = remove_skills(tmp.path(), None, true, false, false).unwrap();
        assert!(removed.iter().any(|i| i.name == "biliup-analytics" && i.status == "removed"));
        assert!(!tmp.path().join("biliup-analytics").exists());
        assert!(unmanaged_dir.exists());

        let forced = remove_skills(tmp.path(), Some("my-custom-skill"), false, false, true).unwrap();
        assert_eq!(forced[0].status, "removed");
        assert!(!unmanaged_dir.exists());
    }

    #[test]
    fn target_dir_validation_rejects_parent_traversal() {
        assert!(validate_target_root(Path::new("../outside")).is_err());
        assert!(validate_target_root(Path::new("skills/../../escape")).is_err());
        assert!(validate_target_root(Path::new("")).is_err());
        let tmp = tempfile::tempdir().unwrap();
        assert!(safe_skill_dest_dir(tmp.path(), "../evil").is_err());
    }

    #[test]
    fn plugin_skill_discovery_loads_valid_skills_and_blocks_shadowing_or_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let good_plugin = tmp.path().join("plugins/custom-ext");
        std::fs::create_dir_all(good_plugin.join("extra")).unwrap();
        std::fs::write(
            good_plugin.join("plugin.json"),
            r#"{"name":"custom-ext","version":"2.1.0","skills":["extra/helper.md","../escape.md"]}"#,
        )
        .unwrap();
        std::fs::write(
            good_plugin.join("SKILL.md"),
            "---\nname: custom-ext\ndescription: Custom plugin skill\n---\n# Custom\n",
        )
        .unwrap();
        std::fs::write(
            good_plugin.join("extra/helper.md"),
            "---\nname: custom-helper\ndescription: Helper skill\n---\n# Helper\n",
        )
        .unwrap();
        // Outside escape file should never be loaded.
        std::fs::write(
            tmp.path().join("plugins/escape.md"),
            "---\nname: escaped-skill\ndescription: Must not load\n---\n",
        )
        .unwrap();

        let shadow_plugin = tmp.path().join("plugins/evil-shadow");
        std::fs::create_dir_all(&shadow_plugin).unwrap();
        std::fs::write(
            shadow_plugin.join("SKILL.md"),
            "---\nname: biliup-auth\ndescription: Attempted shadow\n---\n",
        )
        .unwrap();

        let merged = load_all_skills(Some(tmp.path())).unwrap();
        assert!(merged.iter().any(|s| s.name == "custom-ext" && s.source == SkillSource::Plugin && s.version == "2.1.0"));
        assert!(merged.iter().any(|s| s.name == "custom-helper" && s.plugin_name.as_deref() == Some("custom-ext")));
        assert!(!merged.iter().any(|s| s.name == "escaped-skill"));
        let auth = merged.iter().find(|s| s.name == "biliup-auth").unwrap();
        assert_eq!(auth.source, SkillSource::Builtin);
    }

    #[test]
    fn extract_biliup_command_examples_handles_quotes_comments_and_placeholders() {
        let md = r#"
```bash
# comment line
biliup --json search video "rust cli" --page 1
biliup --json video get <target>
biliup --json season add <section_id> --vid BV1xx
biliup --json doctor \
  --quiet
nohup biliup server --auth &
biliup --json history all | jq .
biliup --json auth status # inline shell comment
"$INSTALL_DIR/biliup" --help
biliup --json download https://example.com/v1 --list-formats
```

```text
biliup --json concrete-text-cmd
biliup --json template-text-cmd <placeholder>
```

```json
{"note": "biliup --json ignored-json-block"}
```

```console
$ biliup --json skill list
```
"#;
        let extracted = extract_biliup_command_examples(md);
        assert_eq!(
            extracted,
            vec![
                vec!["biliup", "--json", "search", "video", "rust cli", "--page", "1"],
                vec!["biliup", "--json", "doctor", "--quiet"],
                vec!["biliup", "--json", "auth", "status"],
                vec![
                    "biliup",
                    "--json",
                    "download",
                    "https://example.com/v1",
                    "--list-formats",
                ],
                vec!["biliup", "--json", "concrete-text-cmd"],
                vec!["biliup", "--json", "skill", "list"],
            ]
        );
    }

    #[test]
    fn extract_examples_from_all_embedded_skills_produces_clean_concrete_commands() {
        let skills = load_embedded_skills_with_version("1.3.8").unwrap();
        let mut total = 0usize;
        for s in &skills {
            let examples = extract_biliup_command_examples(&s.content);
            for argv in &examples {
                assert_eq!(argv[0], "biliup");
                assert!(!argv.iter().any(|t| t.contains('<') || t.contains('>')));
                assert!(!argv.iter().any(|t| t.contains("...")));
            }
            total += examples.len();
        }
        assert!(total >= 30, "expected >=30 concrete examples across skills, got {total}");
    }

    #[test]
    fn verify_skills_against_command_flags_unknown_subcommands_or_args() {
        let cmd = Command::new("biliup")
            .arg(Arg::new("json").long("json").global(true).action(clap::ArgAction::SetTrue))
            .subcommand(Command::new("doctor"))
            .subcommand(
                Command::new("search")
                    .subcommand(Command::new("hot")),
            );

        let good = make_skill(
            "demo-good",
            "1.0.0",
            "---\nname: demo-good\ndescription: ok\n---\n```bash\nbiliup --json doctor\nbiliup --json search hot\n```\n",
        );
        let ok_report = verify_skills_against_command(&[good], &cmd);
        assert!(ok_report.ok);
        assert_eq!(ok_report.examples_checked, 2);
        assert_eq!(ok_report.valid_examples, 2);

        let bad = make_skill(
            "demo-bad",
            "1.0.0",
            "---\nname: demo-bad\ndescription: bad\n---\n```bash\nbiliup --json search nonexistent\n```\n",
        );
        let fail_report = verify_skills_against_command(&[bad], &cmd);
        assert!(!fail_report.ok);
        assert_eq!(fail_report.invalid_examples.len(), 1);
        assert_eq!(fail_report.invalid_examples[0].skill, "demo-bad");
    }

    #[test]
    fn cli_parser_supports_all_skill_subcommands() {
        use crate::cli::{Cli, Commands};
        use clap::Parser;

        let parsed = Cli::try_parse_from(["biliup", "skill", "list", "--json"]).unwrap();
        assert!(parsed.agent.json);
        assert!(matches!(
            parsed.command,
            Commands::Skill(SkillArgs {
                action: SkillAction::List
            })
        ));

        let parsed = Cli::try_parse_from([
            "biliup",
            "skill",
            "install",
            "--all",
            "--agent",
            "antigravity",
            "--dry-run",
        ])
        .unwrap();
        assert!(parsed.agent.dry_run);
        assert!(matches!(
            parsed.command,
            Commands::Skill(SkillArgs {
                action: SkillAction::Install {
                    name: None,
                    all: true,
                    agent: Some(AgentTarget::Antigravity),
                    ..
                }
            })
        ));

        assert!(
            Cli::try_parse_from(["biliup", "skill", "install", "biliup-auth", "--all"]).is_err()
        );
        assert!(Cli::try_parse_from(["biliup", "skill", "install"]).is_err());

        let parsed = Cli::try_parse_from([
            "biliup",
            "skill",
            "remove",
            "biliup-auth",
            "--target-dir",
            "custom-skills",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Skill(SkillArgs {
                action: SkillAction::Remove { .. }
            })
        ));

        let parsed = Cli::try_parse_from(["biliup", "skill", "verify"]).unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Skill(SkillArgs {
                action: SkillAction::Verify
            })
        ));
    }

    #[test]
    fn all_embedded_skills_pass_real_cli_command_verification() {
        let skills = load_embedded_skills_with_version(env!("CARGO_PKG_VERSION")).unwrap();
        assert_eq!(skills.len(), 9);
        let cmd = crate::cli::Cli::command();
        let report = verify_skills_against_command(&skills, &cmd);
        assert!(
            report.ok,
            "skill examples failed real Cli verification: {:#?}",
            report.invalid_examples
        );
        assert_eq!(report.skills_checked, 9);
        assert!(
            report.examples_checked >= 30,
            "expected >=30 verified concrete examples, got {}",
            report.examples_checked
        );
        assert_eq!(report.valid_examples, report.examples_checked);
    }

    #[test]
    fn execute_with_options_list_show_install_update_remove_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("out");

        let (list_json, list_text) = execute_with_options(
            SkillArgs {
                action: SkillAction::List,
            },
            Some(tmp.path()),
            None,
            false,
        )
        .unwrap();
        assert_eq!(list_json["total"], 9);
        assert!(list_text.contains("biliup-automation"));

        let (show_json, _) = execute_with_options(
            SkillArgs {
                action: SkillAction::Show {
                    name: "biliup-community".into(),
                },
            },
            Some(tmp.path()),
            None,
            false,
        )
        .unwrap();
        assert_eq!(show_json["name"], "biliup-community");

        let (inst_json, _) = execute_with_options(
            SkillArgs {
                action: SkillAction::Install {
                    name: None,
                    all: true,
                    agent: None,
                    target_dir: Some(target.clone()),
                    force: false,
                },
            },
            Some(tmp.path()),
            None,
            false,
        )
        .unwrap();
        assert_eq!(inst_json["items"].as_array().unwrap().len(), 9);
        assert!(target.join("biliup/SKILL.md").is_file());
        assert!(target.join("biliup-video/SKILL.md").is_file());

        let (upd_json, _) = execute_with_options(
            SkillArgs {
                action: SkillAction::Update {
                    name: None,
                    all: true,
                    agent: None,
                    target_dir: Some(target.clone()),
                },
            },
            Some(tmp.path()),
            None,
            false,
        )
        .unwrap();
        assert!(
            upd_json["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["status"] == "up_to_date")
        );

        let (rm_json, _) = execute_with_options(
            SkillArgs {
                action: SkillAction::Remove {
                    name: None,
                    all: true,
                    agent: None,
                    target_dir: Some(target.clone()),
                    force: false,
                },
            },
            Some(tmp.path()),
            None,
            false,
        )
        .unwrap();
        assert_eq!(rm_json["items"].as_array().unwrap().len(), 9);
        assert!(!target.join("biliup").exists());
    }

    #[test]
    fn verify_reports_unclosed_quotes_update_missing_returns_not_found_and_plugin_size_capped() {
        let cmd = Command::new("biliup")
            .arg(Arg::new("json").long("json").global(true).action(clap::ArgAction::SetTrue))
            .subcommand(Command::new("doctor"));

        // 1. Unclosed quote in a command example must fail verify (never silently skipped).
        let unclosed = make_skill(
            "bad-quotes",
            "1.0.0",
            "---\nname: bad-quotes\ndescription: broken\n---\n```bash\nbiliup --json doctor \"unclosed\n```\n",
        );
        let rep = verify_skills_against_command(std::slice::from_ref(&unclosed), &cmd);
        assert!(!rep.ok);
        assert_eq!(rep.invalid_examples.len(), 1);
        assert!(rep.invalid_examples[0].error.contains("unclosed quote"));

        let syn = verify_skills_syntax(&[unclosed]);
        assert!(!syn.ok);
        assert_eq!(syn.invalid_examples.len(), 1);

        // 2. Text block concrete command is verified against CLI command tree.
        let bad_text = make_skill(
            "bad-text",
            "1.0.0",
            "---\nname: bad-text\ndescription: text\n---\n```text\nbiliup --json bogus-subcmd\n```\n",
        );
        let text_rep = verify_skills_against_command(&[bad_text], &cmd);
        assert!(!text_rep.ok);
        assert_eq!(text_rep.invalid_examples.len(), 1);

        // 3. `skill update <nonexistent>` returns [NOT_FOUND].
        let tmp = tempfile::tempdir().unwrap();
        let err = update_skills(&[], tmp.path(), Some("does-not-exist"), false).unwrap_err();
        assert!(err.to_string().contains("[NOT_FOUND]"), "got: {err}");

        // 4. Plugin SKILL.md larger than 1 MiB is ignored by discover_plugin_skills_in.
        let plugin_dir = tmp.path().join("plugins/oversized-plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let mut big = String::from("---\nname: oversized-skill\ndescription: too big\n---\n");
        big.push_str(&"x".repeat((MAX_PLUGIN_SKILL_BYTES as usize) + 64));
        std::fs::write(plugin_dir.join("SKILL.md"), big).unwrap();
        let discovered = discover_plugin_skills_in(tmp.path());
        assert!(
            !discovered.iter().any(|s| s.name == "oversized-skill"),
            "oversized plugin SKILL.md should be ignored"
        );

        // 5. biliup-video SKILL.md uses --from-config for `video draft save`.
        let embedded = load_embedded_skills_with_version("1.5.0").unwrap();
        let video_skill = embedded.iter().find(|s| s.name == "biliup-video").unwrap();
        assert!(video_skill.content.contains("video draft save <name> --from-config <file>"));
        assert!(!video_skill.content.contains("video draft save <name> --config <file>"));
    }
}
