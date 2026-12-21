//! Self-management commands (`biliup self version|completions|update`):
//! pure-Rust shell completion generation directly from `&clap::Command` (zero
//! extra Cargo crates), installation source detection (npm `@biliup/cli` vs
//! Cargo vs standalone binary), and GitHub Release update checking
//! (Issue #1963, Part 1.10).

use crate::agent::context::GlobalAgentFlags;
use crate::agent::error::{AgentError, AgentResult};
use crate::agent::protocol::{OUTPUT_PROTOCOL_VERSION, redact_str};
use clap::{Args, Command, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

/// Default GitHub Releases API endpoint used by `biliup self update --check`.
pub const GITHUB_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/biliup/biliup/releases/latest";

/// Default human-facing GitHub Releases page.
pub const GITHUB_RELEASES_PAGE: &str = "https://github.com/biliup/biliup/releases/latest";

/// Supported shells for pure-Rust completion script generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

impl CompletionShell {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Powershell => "powershell",
        }
    }
}

/// Detected distribution channel of the current `biliup` executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallSource {
    Npm,
    Cargo,
    Standalone,
    Unknown,
}

impl InstallSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Cargo => "cargo",
            Self::Standalone => "standalone",
            Self::Unknown => "unknown",
        }
    }

    pub const fn upgrade_command(self) -> &'static str {
        match self {
            Self::Npm => "npm install -g @biliup/cli@latest",
            Self::Cargo => "cargo install biliup-cli --locked",
            Self::Standalone | Self::Unknown => {
                "Download the latest binary from https://github.com/biliup/biliup/releases/latest"
            }
        }
    }
}

/// CLI arguments for `biliup self ...`.
#[derive(Debug, Clone, Args)]
pub struct SelfCmd {
    #[command(subcommand)]
    pub action: SelfSubcommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SelfSubcommand {
    /// Print CLI version, platform, enabled features, and installation source
    Version,
    /// Generate shell completion scripts (`bash`, `zsh`, `fish`, `powershell`)
    Completions {
        /// Target shell
        #[arg(value_enum)]
        shell: CompletionShell,
    },
    /// Check for new releases and show upgrade instructions for the detected installation method
    Update {
        /// Only check for updates without modifying any files
        #[arg(long)]
        check: bool,
        /// Override GitHub Releases API URL (for mirrors or testing)
        #[arg(long, hide = true)]
        api_url: Option<String>,
    },
}

/// Detects whether the current binary was installed via npm (`@biliup/cli`), Cargo, or standalone.
pub fn detect_install_source(exe_path: Option<&Path>, npm_hint: Option<&str>) -> InstallSource {
    if let Some(hint) = npm_hint.map(str::trim).filter(|s| !s.is_empty())
        && (hint.contains("npm") || hint.contains("pnpm") || hint.contains("yarn"))
    {
        return InstallSource::Npm;
    }
    let Some(path) = exe_path else {
        return InstallSource::Unknown;
    };
    let normalized = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    if normalized.contains("node_modules/@biliup/")
        || normalized.contains("node_modules/.pnpm/@biliup")
        || normalized.contains("node_modules/biliup")
        || (normalized.contains("node_modules") && normalized.contains("biliup"))
    {
        return InstallSource::Npm;
    }
    if normalized.contains("/.cargo/bin/") {
        return InstallSource::Cargo;
    }
    InstallSource::Standalone
}

/// Pure-Rust SemVer comparison handling optional leading `v` and `-prerelease` suffixes.
pub fn compare_semver(current: &str, latest: &str) -> Option<Ordering> {
    let a = parse_semver(current)?;
    let b = parse_semver(latest)?;
    match (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)) {
        Ordering::Equal => match (a.3.is_empty(), b.3.is_empty()) {
            (true, true) => Some(Ordering::Equal),
            (true, false) => Some(Ordering::Greater), // stable > prerelease
            (false, true) => Some(Ordering::Less),    // prerelease < stable
            (false, false) => Some(a.3.cmp(&b.3)),
        },
        other => Some(other),
    }
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64, String)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, p.to_string()),
        None => (without_build, String::new()),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch, pre))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub html_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_excerpt: Option<String>,
}

/// Fetches the latest release metadata from GitHub Releases API (or a custom mirror URL).
pub async fn fetch_latest_release(
    api_url: &str,
    proxy: Option<&str>,
    timeout: Option<Duration>,
) -> AgentResult<ReleaseInfo> {
    let mut builder = biliup::http_client_builder()
        .user_agent(format!("biliup-cli/{}", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout.unwrap_or_else(|| Duration::from_secs(15)));
    if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        let rp = reqwest::Proxy::all(p).map_err(|e| {
            AgentError::invalid_argument(format!("Invalid proxy URL: {}", e.without_url()))
        })?;
        builder = builder.proxy(rp);
    }
    let client = builder.build().map_err(AgentError::from)?;
    let resp = client
        .get(api_url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(AgentError::from)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            403 | 429 => AgentError::rate_limited(format!(
                "GitHub Releases API rate-limited or forbidden (HTTP {})",
                status.as_u16()
            )),
            404 => AgentError::not_found("GitHub latest release endpoint returned 404"),
            500..=599 => AgentError::upstream_error(format!(
                "GitHub Releases API returned HTTP {}",
                status.as_u16()
            )),
            _ => AgentError::upstream_error(format!(
                "GitHub Releases API returned HTTP {}",
                status.as_u16()
            ))
            .with_retryable(false),
        });
    }
    let val: Value = resp.json().await.map_err(AgentError::from)?;
    let tag_name = val
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| AgentError::upstream_error("Release response missing tag_name"))?
        .to_string();
    let version = tag_name.trim_start_matches(['v', 'V']).to_string();
    let html_url = val
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or(GITHUB_RELEASES_PAGE)
        .to_string();
    let published_at = val
        .get("published_at")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let notes_excerpt = val
        .get("body")
        .and_then(Value::as_str)
        .map(|b| {
            let trimmed = b.trim();
            if trimmed.chars().count() > 240 {
                let short: String = trimmed.chars().take(240).collect();
                format!("{short}...")
            } else {
                trimmed.to_string()
            }
        })
        .filter(|s| !s.is_empty());

    Ok(ReleaseInfo {
        tag_name,
        version,
        html_url,
        published_at,
        notes_excerpt,
    })
}

/// Executes `biliup self ...` and returns structured `(json_data, human_text)`.
pub async fn run_self_cmd(
    cmd: &SelfCmd,
    root: &Command,
    flags: &GlobalAgentFlags,
    proxy: Option<&str>,
) -> AgentResult<(Value, String)> {
    let exe_path = std::env::current_exe().ok();
    let npm_hint = std::env::var("npm_execpath").ok();
    let install_source = detect_install_source(exe_path.as_deref(), npm_hint.as_deref());

    match &cmd.action {
        SelfSubcommand::Version => {
            let version = env!("CARGO_PKG_VERSION");
            let features: Vec<&str> = if cfg!(feature = "fleet-net") {
                vec!["fleet-net"]
            } else {
                Vec::new()
            };
            let safe_exe = exe_path
                .as_ref()
                .map(|p| redact_str(&p.display().to_string()));
            let data = json!({
                "version": version,
                "protocol_version": OUTPUT_PROTOCOL_VERSION,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "family": std::env::consts::FAMILY,
                "features": features,
                "install_source": install_source,
                "executable": safe_exe,
            });
            let human = format!(
                "biliup v{} ({}/{})\nProtocol: v{}\nInstall source: {}\nFeatures: {}",
                version,
                std::env::consts::OS,
                std::env::consts::ARCH,
                OUTPUT_PROTOCOL_VERSION,
                install_source.as_str(),
                if features.is_empty() {
                    "none".to_string()
                } else {
                    features.join(", ")
                }
            );
            Ok((data, human))
        }
        SelfSubcommand::Completions { shell } => {
            let script = generate_completions(root, *shell);
            let bin_name = canonical_binary_name(root);
            let data = json!({
                "shell": shell,
                "binary": bin_name,
                "script": script,
            });
            // In human mode, emit the raw completion script so shell redirection works directly.
            Ok((data, script))
        }
        SelfSubcommand::Update { check, api_url } => {
            if !*check && flags.read_only {
                return Err(AgentError::read_only_mode("self.update"));
            }
            let current = env!("CARGO_PKG_VERSION");
            let url = api_url.as_deref().unwrap_or(GITHUB_LATEST_RELEASE_API);
            let release = fetch_latest_release(url, proxy, flags.timeout).await?;
            let update_available =
                compare_semver(current, &release.version) == Some(Ordering::Less);
            let upgrade_cmd = install_source.upgrade_command();

            let data = json!({
                "current_version": current,
                "latest_version": release.version,
                "latest_tag": release.tag_name,
                "update_available": update_available,
                "check_only": *check || flags.dry_run,
                "install_source": install_source,
                "upgrade_command": upgrade_cmd,
                "release_url": release.html_url,
                "published_at": release.published_at,
                "notes_excerpt": release.notes_excerpt,
            });
            let human = if update_available {
                format!(
                    "Update available: v{current} -> {}\nInstall source: {}\nUpgrade: {}\nRelease: {}",
                    release.tag_name,
                    install_source.as_str(),
                    upgrade_cmd,
                    release.html_url
                )
            } else {
                format!(
                    "biliup v{current} is already up to date (latest: {}).\nInstall source: {}",
                    release.tag_name,
                    install_source.as_str()
                )
            };
            Ok((data, human))
        }
    }
}

fn canonical_binary_name(cmd: &Command) -> String {
    let raw = cmd.get_bin_name().unwrap_or_else(|| cmd.get_name());
    if raw == "biliup-cli" {
        "biliup".to_string()
    } else {
        raw.to_string()
    }
}

/// Pure-Rust shell completion generator directly traversing `&clap::Command`.
pub fn generate_completions(root: &Command, shell: CompletionShell) -> String {
    let mut built = root.clone();
    built.build();
    let bin = canonical_binary_name(&built);
    let mut specs = Vec::new();
    collect_completion_nodes(&built, &[], &mut specs);

    match shell {
        CompletionShell::Bash => render_bash(&bin, &specs),
        CompletionShell::Zsh => render_zsh(&bin, &specs),
        CompletionShell::Fish => render_fish(&bin, &specs),
        CompletionShell::Powershell => render_powershell(&bin, &specs),
    }
}

struct CompletionNode {
    path: Vec<String>,
    subcommands: Vec<(String, String)>,
    flags: Vec<CompletionFlag>,
}

struct CompletionFlag {
    long: Option<String>,
    short: Option<char>,
    help: String,
    possible_values: Vec<String>,
}

fn collect_completion_nodes(cmd: &Command, path: &[String], out: &mut Vec<CompletionNode>) {
    let subcommands: Vec<(String, String)> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help" && !s.is_hide_set())
        .map(|s| {
            (
                s.get_name().to_string(),
                s.get_about().map(ToString::to_string).unwrap_or_default(),
            )
        })
        .collect();

    let flags: Vec<CompletionFlag> = cmd
        .get_arguments()
        .filter(|a| {
            let id = a.get_id().as_str();
            id != "help"
                && id != "version"
                && !a.is_hide_set()
                && (a.get_long().is_some() || a.get_short().is_some())
        })
        .map(|a| CompletionFlag {
            long: a.get_long().map(ToOwned::to_owned),
            short: a.get_short(),
            help: a.get_help().map(ToString::to_string).unwrap_or_default(),
            possible_values: a
                .get_possible_values()
                .into_iter()
                .filter(|pv| !pv.is_hide_set())
                .map(|pv| pv.get_name().to_string())
                .collect(),
        })
        .collect();

    out.push(CompletionNode {
        path: path.to_vec(),
        subcommands,
        flags,
    });

    for sub in cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help" && !s.is_hide_set())
    {
        let mut child_path = path.to_vec();
        child_path.push(sub.get_name().to_string());
        collect_completion_nodes(sub, &child_path, out);
    }
}

fn render_bash(bin: &str, nodes: &[CompletionNode]) -> String {
    let fn_name = format!("_{}_completions", sanitize_ident(bin));
    let mut out = String::new();
    let _ = writeln!(out, "# Bash completion for {bin} (generated by `biliup self completions bash`)");
    let _ = writeln!(out, "{fn_name}() {{");
    let _ = writeln!(out, "    local cur prev cmd_path=\"\" i word");
    let _ = writeln!(out, "    COMPREPLY=()");
    let _ = writeln!(out, "    cur=\"${{COMP_WORDS[COMP_CWORD]}}\"");
    let _ = writeln!(out, "    prev=\"${{COMP_WORDS[COMP_CWORD-1]}}\"");
    let _ = writeln!(out, "    for ((i=1; i < COMP_CWORD; i++)); do");
    let _ = writeln!(out, "        word=\"${{COMP_WORDS[i]}}\"");
    let _ = writeln!(out, "        [[ \"$word\" == -* ]] && continue");
    let _ = writeln!(out, "        if [[ -z \"$cmd_path\" ]]; then cmd_path=\"$word\"; else cmd_path=\"$cmd_path/$word\"; fi");
    let _ = writeln!(out, "    done");
    let _ = writeln!(out, "    case \"$cmd_path\" in");

    for node in nodes {
        let key = node.path.join("/");
        let mut words: Vec<String> = node
            .subcommands
            .iter()
            .map(|(n, _)| n.clone())
            .collect();
        for flag in &node.flags {
            if let Some(long) = &flag.long {
                words.push(format!("--{long}"));
            }
            if let Some(short) = flag.short {
                words.push(format!("-{short}"));
            }
        }
        words.push("--help".into());

        let _ = writeln!(out, "        \"{key}\")");
        // Handle enum value completion for `--flag <value>`
        let enum_flags: Vec<&CompletionFlag> = node
            .flags
            .iter()
            .filter(|f| !f.possible_values.is_empty())
            .collect();
        if !enum_flags.is_empty() {
            let _ = writeln!(out, "            case \"$prev\" in");
            for f in enum_flags {
                let mut pats = Vec::new();
                if let Some(l) = &f.long {
                    pats.push(format!("--{l}"));
                }
                if let Some(s) = f.short {
                    pats.push(format!("-{s}"));
                }
                let _ = writeln!(
                    out,
                    "                {}) COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") ); return 0 ;;",
                    pats.join("|"),
                    f.possible_values.join(" ")
                );
            }
            let _ = writeln!(out, "            esac");
        }
        let _ = writeln!(
            out,
            "            COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") )",
            words.join(" ")
        );
        let _ = writeln!(out, "            return 0");
        let _ = writeln!(out, "            ;;");
    }

    let _ = writeln!(out, "    esac");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "complete -o default -F {fn_name} {bin}");
    out
}

fn render_zsh(bin: &str, nodes: &[CompletionNode]) -> String {
    let fn_name = format!("_{}", sanitize_ident(bin));
    let mut out = String::new();
    let _ = writeln!(out, "#compdef {bin}");
    let _ = writeln!(out, "# Zsh completion for {bin} (generated by `biliup self completions zsh`)");
    let _ = writeln!(out);
    let _ = writeln!(out, "{fn_name}() {{");
    let _ = writeln!(out, "    local -a commands opts");
    let _ = writeln!(out, "    local cmd_path=\"\" i word");
    let _ = writeln!(out, "    for ((i=2; i < CURRENT; i++)); do");
    let _ = writeln!(out, "        word=\"${{words[i]}}\"");
    let _ = writeln!(out, "        [[ \"$word\" == -* ]] && continue");
    let _ = writeln!(out, "        if [[ -z \"$cmd_path\" ]]; then cmd_path=\"$word\"; else cmd_path=\"$cmd_path/$word\"; fi");
    let _ = writeln!(out, "    done");
    let _ = writeln!(out, "    case \"$cmd_path\" in");

    for node in nodes {
        let key = node.path.join("/");
        let _ = writeln!(out, "        \"{key}\")");
        if !node.subcommands.is_empty() {
            let _ = writeln!(out, "            commands=(");
            for (name, about) in &node.subcommands {
                let _ = writeln!(
                    out,
                    "                '{}:{}'",
                    escape_single_quote(name),
                    escape_single_quote(&sanitize_single_line(about))
                );
            }
            let _ = writeln!(out, "            )");
            let _ = writeln!(out, "            _describe 'command' commands");
        }
        if !node.flags.is_empty() {
            let _ = writeln!(out, "            opts=(");
            for flag in &node.flags {
                let desc = escape_single_quote(&sanitize_single_line(&flag.help));
                let values = if flag.possible_values.is_empty() {
                    String::new()
                } else {
                    format!(":value:({})", flag.possible_values.join(" "))
                };
                if let Some(long) = &flag.long {
                    let _ = writeln!(out, "                '--{long}[{desc}]{values}'");
                }
                if let Some(short) = flag.short {
                    let _ = writeln!(out, "                '-{short}[{desc}]{values}'");
                }
            }
            let _ = writeln!(out, "            )");
            let _ = writeln!(out, "            _arguments -s $opts");
        }
        let _ = writeln!(out, "            ;;");
    }

    let _ = writeln!(out, "    esac");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "compdef {fn_name} {bin}");
    out
}

fn render_fish(bin: &str, nodes: &[CompletionNode]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Fish completion for {bin} (generated by `biliup self completions fish`)");
    for node in nodes {
        let cond = if node.path.is_empty() {
            "__fish_use_subcommand".to_string()
        } else {
            let parts: Vec<String> = node
                .path
                .iter()
                .map(|p| format!("__fish_seen_subcommand_from {p}"))
                .collect();
            parts.join("; and ")
        };

        for (sub, about) in &node.subcommands {
            let _ = writeln!(
                out,
                "complete -c {bin} -f -n '{cond}' -a '{sub}' -d '{}'",
                escape_single_quote(&sanitize_single_line(about))
            );
        }

        for flag in &node.flags {
            let mut line = format!("complete -c {bin} -n '{cond}'");
            if let Some(long) = &flag.long {
                let _ = write!(line, " -l '{long}'");
            }
            if let Some(short) = flag.short {
                let _ = write!(line, " -s '{short}'");
            }
            if !flag.possible_values.is_empty() {
                let _ = write!(line, " -r -f -a '{}'", flag.possible_values.join(" "));
            }
            let desc = sanitize_single_line(&flag.help);
            if !desc.is_empty() {
                let _ = write!(line, " -d '{}'", escape_single_quote(&desc));
            }
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

fn render_powershell(bin: &str, nodes: &[CompletionNode]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# PowerShell completion for {bin} (generated by `biliup self completions powershell`)"
    );
    let _ = writeln!(
        out,
        "Register-ArgumentCompleter -Native -CommandName '{bin}' -ScriptBlock {{"
    );
    let _ = writeln!(out, "    param($wordToComplete, $commandAst, $cursorPosition)");
    let _ = writeln!(out, "    $elements = @($commandAst.CommandElements | ForEach-Object {{ $_.Extent.Text }})");
    let _ = writeln!(out, "    $pathParts = @()");
    let _ = writeln!(out, "    for ($i = 1; $i -lt $elements.Count; $i++) {{");
    let _ = writeln!(out, "        $token = $elements[$i]");
    let _ = writeln!(out, "        if ($token -eq $wordToComplete -and $i -eq ($elements.Count - 1)) {{ break }}");
    let _ = writeln!(out, "        if ($token.StartsWith('-')) {{ continue }}");
    let _ = writeln!(out, "        $pathParts += $token");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "    $cmdPath = $pathParts -join '/'");
    let _ = writeln!(out, "    $candidates = switch ($cmdPath) {{");

    for node in nodes {
        let key = node.path.join("/");
        let _ = writeln!(out, "        '{key}' {{");
        let _ = writeln!(out, "            @(");
        for (sub, about) in &node.subcommands {
            let desc = escape_ps_single(&sanitize_single_line(about));
            let _ = writeln!(
                out,
                "                [System.Management.Automation.CompletionResult]::new('{sub}', '{sub}', 'ParameterValue', '{desc}')"
            );
        }
        for flag in &node.flags {
            let desc = escape_ps_single(&sanitize_single_line(&flag.help));
            if let Some(long) = &flag.long {
                let _ = writeln!(
                    out,
                    "                [System.Management.Automation.CompletionResult]::new('--{long}', '--{long}', 'ParameterName', '{desc}')"
                );
            }
            if let Some(short) = flag.short {
                let _ = writeln!(
                    out,
                    "                [System.Management.Automation.CompletionResult]::new('-{short}', '-{short}', 'ParameterName', '{desc}')"
                );
            }
        }
        let _ = writeln!(out, "            )");
        let _ = writeln!(out, "        }}");
    }

    let _ = writeln!(out, "        default {{ @() }}");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(
        out,
        "    $candidates | Where-Object {{ $_.CompletionText -like \"$wordToComplete*\" }}"
    );
    let _ = writeln!(out, "}}");
    out
}

fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn sanitize_single_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

fn escape_single_quote(s: &str) -> String {
    s.replace('\'', "'\\''")
}

fn escape_ps_single(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::CommandFactory;

    #[test]
    fn generates_completions_for_all_four_shells_from_clap_command() {
        let cmd = Cli::command();

        let bash = generate_completions(&cmd, CompletionShell::Bash);
        assert!(bash.contains("complete -o default -F _biliup_completions biliup"));
        assert!(bash.contains("download"));
        assert!(bash.contains("--quality"));
        assert!(bash.contains("bda2"));

        let zsh = generate_completions(&cmd, CompletionShell::Zsh);
        assert!(zsh.contains("#compdef biliup"));
        assert!(zsh.contains("compdef _biliup biliup"));
        assert!(zsh.contains("--chunk-size"));

        let fish = generate_completions(&cmd, CompletionShell::Fish);
        assert!(fish.contains("complete -c biliup"));
        assert!(fish.contains("__fish_use_subcommand"));
        assert!(fish.contains("__fish_seen_subcommand_from upload"));

        let ps = generate_completions(&cmd, CompletionShell::Powershell);
        assert!(ps.contains("Register-ArgumentCompleter -Native -CommandName 'biliup'"));
        assert!(ps.contains("CompletionResult"));
        assert!(ps.contains("--user-cookie"));
    }

    #[test]
    fn detects_install_source_and_compares_semver() {
        assert_eq!(
            detect_install_source(
                Some(Path::new("/usr/local/lib/node_modules/@biliup/linux-x64-gnu/bin/biliup")),
                None
            ),
            InstallSource::Npm
        );
        assert_eq!(
            detect_install_source(
                Some(Path::new("C:\\Users\\dev\\AppData\\Roaming\\npm\\node_modules\\@biliup\\win32-x64\\bin\\biliup.exe")),
                None
            ),
            InstallSource::Npm
        );
        assert_eq!(
            detect_install_source(Some(Path::new("/home/dev/.cargo/bin/biliup")), None),
            InstallSource::Cargo
        );
        assert_eq!(
            detect_install_source(Some(Path::new("/usr/local/bin/biliup")), None),
            InstallSource::Standalone
        );

        assert_eq!(compare_semver("1.4.0", "v1.5.0"), Some(Ordering::Less));
        assert_eq!(compare_semver("1.4.0", "v1.4.0"), Some(Ordering::Equal));
        assert_eq!(compare_semver("1.4.0-rc.1", "1.4.0"), Some(Ordering::Less));
        assert_eq!(compare_semver("2.0.0", "1.9.9"), Some(Ordering::Greater));
    }

    #[tokio::test]
    async fn self_update_check_queries_github_release_endpoint() {
        let app = axum::Router::new().route(
            "/latest",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "tag_name": "v99.0.0",
                    "html_url": "https://github.com/biliup/biliup/releases/tag/v99.0.0",
                    "published_at": "2026-12-20T00:00:00Z",
                    "body": "Major agent-first CLI release."
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cmd = SelfCmd {
            action: SelfSubcommand::Update {
                check: true,
                api_url: Some(format!("http://{addr}/latest")),
            },
        };
        let (val, human) =
            run_self_cmd(&cmd, &Cli::command(), &GlobalAgentFlags::default(), None)
                .await
                .unwrap();
        assert_eq!(val["update_available"], json!(true));
        assert_eq!(val["latest_version"], json!("99.0.0"));
        assert!(human.contains("v99.0.0"));

        // Non-check update is rejected under --read-only
        let ro_cmd = SelfCmd {
            action: SelfSubcommand::Update {
                check: false,
                api_url: Some(format!("http://{addr}/latest")),
            },
        };
        let ro_flags = GlobalAgentFlags {
            read_only: true,
            ..Default::default()
        };
        let ro_err = run_self_cmd(&ro_cmd, &Cli::command(), &ro_flags, None)
            .await
            .unwrap_err();
        assert_eq!(ro_err.code, crate::agent::error::ErrorCode::ReadOnlyMode);

        // `self version` returns structured version and protocol info
        let ver_cmd = SelfCmd {
            action: SelfSubcommand::Version,
        };
        let (ver_val, ver_human) =
            run_self_cmd(&ver_cmd, &Cli::command(), &GlobalAgentFlags::default(), None)
                .await
                .unwrap();
        assert_eq!(ver_val["version"], json!(env!("CARGO_PKG_VERSION")));
        assert_eq!(ver_val["protocol_version"], json!(OUTPUT_PROTOCOL_VERSION));
        assert!(ver_human.contains(env!("CARGO_PKG_VERSION")));

        server.abort();
    }
}
