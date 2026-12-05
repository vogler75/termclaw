//! Port of coding-agents/registry.js: all supported coding agents with their install commands, MCP config
//! file (JSON or TOML) and skills folder, per scope.
use crate::base::{entry, non_empty, CodingAgent, Format, Install, McpFile, Style};
use crate::target::{Detect, Loc};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

fn home(rel: &str) -> Option<Loc> {
    Some(Loc::home(rel))
}
fn proj(rel: &str) -> Option<Loc> {
    Some(Loc::project(rel))
}
fn json_file(l: Option<Loc>) -> Option<McpFile> {
    l.map(|loc| McpFile { loc, format: Format::Json })
}
fn ne(v: &Value) -> Option<Value> {
    non_empty(v).cloned()
}
fn val(v: &Value) -> Option<Value> {
    Some(v.clone())
}
fn mcp_servers(_: &Detect) -> &'static str {
    "mcpServers"
}

/// OpenCode v1 keeps servers directly under `mcp`, v2 under `mcp.servers`.
pub fn opencode_is_v1(det: &Detect) -> bool {
    static V1: OnceLock<Regex> = OnceLock::new();
    static V2: OnceLock<Regex> = OnceLock::new();
    let v = &det.version;
    V1.get_or_init(|| Regex::new(r"\b1\.\d+\.\d+").unwrap()).is_match(v) && !V2.get_or_init(|| Regex::new(r"\bv?2\.\d+").unwrap()).is_match(v)
}

#[allow(clippy::too_many_arguments)]
fn json_agent(
    id: &'static str,
    name: &'static str,
    bin: &'static str,
    homepage: &'static str,
    install: Install,
    files: (Option<Loc>, Option<Loc>),
    skills: (Option<Loc>, Option<Loc>),
    style: Style,
    notes: &'static str,
) -> CodingAgent {
    let scopes = |p: bool, u: bool| {
        let mut v = vec![];
        if p {
            v.push("project");
        }
        if u {
            v.push("user");
        }
        v
    };
    CodingAgent {
        id,
        name,
        bin,
        version_args: "--version",
        homepage,
        install,
        mcp_scopes: scopes(files.0.is_some(), files.1.is_some()),
        skill_scopes: scopes(skills.0.is_some(), skills.1.is_some()),
        notes,
        mcp_project: json_file(files.0),
        mcp_user: json_file(files.1),
        skills_project: skills.0,
        skills_user: skills.1,
        style,
    }
}

fn inst(posix: &'static str, powershell: &'static str) -> Install {
    Install { posix: Some(posix), powershell: Some(powershell), npm: None }
}

fn build() -> Vec<CodingAgent> {
    // --- Claude Code: https://code.claude.com/docs/en/mcp, /skills
    let claude = json_agent(
        "claude",
        "Claude Code",
        "claude",
        "https://code.claude.com/docs",
        inst("curl -fsSL https://claude.ai/install.sh | bash", "irm https://claude.ai/install.ps1 | iex"),
        (proj(".mcp.json"), home(".claude.json")),
        (proj(".claude/skills"), home(".claude/skills")),
        Style::Json {
            key: mcp_servers,
            stdio: |s, _| entry(vec![("type", Some(json!("stdio"))), ("command", val(&s["command"])), ("args", val(&s["args"])), ("env", ne(&s["env"]))]),
            http: |s, _| entry(vec![("type", Some(json!("http"))), ("url", val(&s["url"])), ("headers", ne(&s["headers"]))]),
        },
        "User scope edits ~/.claude.json; close running Claude sessions first, they rewrite that file. Project servers in .mcp.json need a one-time approval in Claude.",
    );

    // --- OpenAI Codex CLI: config.toml [mcp_servers.<name>] (global only); skills in .agents/skills
    let codex = CodingAgent {
        id: "codex",
        name: "Codex CLI",
        bin: "codex",
        version_args: "--version",
        homepage: "https://github.com/openai/codex",
        install: inst("curl -fsSL https://chatgpt.com/codex/install.sh | sh", "irm https://chatgpt.com/codex/install.ps1 | iex"),
        mcp_scopes: vec!["user"],
        skill_scopes: vec!["project", "user"],
        notes: "MCP servers are global (~/.codex/config.toml); choose user scope to deploy them.",
        mcp_project: None,
        mcp_user: Some(McpFile { loc: Loc::home(".codex/config.toml"), format: Format::Toml }),
        skills_project: proj(".agents/skills"),
        skills_user: home(".agents/skills"),
        style: Style::Toml,
    };

    // --- OpenCode: v2 keeps servers under mcp.servers, v1 directly under mcp.
    let opencode = json_agent(
        "opencode",
        "OpenCode",
        "opencode",
        "https://opencode.ai/docs",
        inst(
            "curl -fsSL https://opencode.ai/v2/install | bash",
            "npm config set allow-scripts=@opencode/cli --location=user; npm install -g @opencode/cli",
        ),
        (proj("opencode.json"), home(".config/opencode/opencode.json")),
        (proj(".opencode/skills"), home(".config/opencode/skills")),
        Style::Json {
            key: |det| if opencode_is_v1(det) { "mcp" } else { "mcp.servers" },
            stdio: |s, det| {
                let mut cmd = vec![s["command"].clone()];
                cmd.extend(s["args"].as_array().cloned().unwrap_or_default());
                entry(vec![
                    ("type", Some(json!("local"))),
                    ("command", Some(Value::Array(cmd))),
                    ("environment", ne(&s["env"])),
                    ("enabled", opencode_is_v1(det).then(|| json!(true))),
                ])
            },
            http: |s, det| {
                entry(vec![
                    ("type", Some(json!("remote"))),
                    ("url", val(&s["url"])),
                    ("headers", ne(&s["headers"])),
                    ("enabled", opencode_is_v1(det).then(|| json!(true))),
                ])
            },
        },
        "Writes opencode.json; if you use opencode.jsonc, keep the servers there manually.",
    );

    // --- Google Antigravity CLI (agy): https://antigravity.google/docs/mcp?tab=cli
    let agy = json_agent(
        "agy",
        "Antigravity CLI (agy)",
        "agy",
        "https://antigravity.google/docs",
        inst("curl -fsSL https://antigravity.google/cli/install.sh | bash", "irm https://antigravity.google/cli/install.ps1 | iex"),
        (proj(".agents/mcp_config.json"), home(".gemini/config/mcp_config.json")),
        (proj(".agents/skills"), home(".gemini/antigravity-cli/skills")),
        Style::Json {
            key: mcp_servers,
            stdio: |s, _| entry(vec![("command", val(&s["command"])), ("args", val(&s["args"])), ("env", ne(&s["env"]))]),
            http: |s, _| entry(vec![("serverUrl", val(&s["url"])), ("headers", ne(&s["headers"]))]),
        },
        "",
    );

    // --- GitHub Copilot CLI: .mcp.json (project) and ~/.copilot/mcp-config.json (user)
    let copilot = json_agent(
        "copilot",
        "GitHub Copilot CLI",
        "copilot",
        "https://github.com/github/copilot-cli",
        inst(
            "curl -fsSL https://gh.io/copilot-install | bash",
            "winget install --id GitHub.Copilot --exact --accept-source-agreements --accept-package-agreements --disable-interactivity",
        ),
        (proj(".mcp.json"), home(".copilot/mcp-config.json")),
        (proj(".github/skills"), home(".copilot/skills")),
        Style::Json {
            key: mcp_servers,
            stdio: |s, _| {
                entry(vec![
                    ("type", Some(json!("local"))),
                    ("command", val(&s["command"])),
                    ("args", val(&s["args"])),
                    ("env", ne(&s["env"])),
                    ("tools", Some(json!(["*"]))),
                ])
            },
            http: |s, _| {
                entry(vec![("type", Some(json!("http"))), ("url", val(&s["url"])), ("headers", ne(&s["headers"])), ("tools", Some(json!(["*"])))])
            },
        },
        "Project scope writes .mcp.json (passed automatically to Copilot ACP via --additional-mcp-config). User scope writes ~/.copilot/mcp-config.json.",
    );

    // --- pi (Earendil): MCP since 1.0
    let pi = json_agent(
        "pi",
        "pi",
        "pi",
        "https://pi.dev",
        inst("curl -fsSL https://pi.dev/install.sh | sh", "irm https://pi.dev/install.ps1 | iex"),
        (proj(".pi/mcp.json"), home(".pi/agent/mcp.json")),
        (proj(".pi/skills"), home(".pi/agent/skills")),
        Style::Json {
            key: mcp_servers,
            stdio: |s, _| entry(vec![("command", val(&s["command"])), ("args", val(&s["args"])), ("env", ne(&s["env"]))]),
            http: |s, _| entry(vec![("url", val(&s["url"])), ("headers", ne(&s["headers"]))]),
        },
        "On native Windows pi needs Git Bash for its bash tool.",
    );

    // --- Cursor CLI (binary "cursor-agent", newer installs also "agent")
    let cursor = json_agent(
        "cursor",
        "Cursor CLI",
        "cursor-agent",
        "https://cursor.com/docs/cli",
        inst("curl https://cursor.com/install -fsS | bash", "irm 'https://cursor.com/install?win32=true' | iex"),
        (proj(".cursor/mcp.json"), home(".cursor/mcp.json")),
        (proj(".cursor/skills"), home(".cursor/skills")),
        Style::Json {
            key: mcp_servers,
            stdio: |s, _| entry(vec![("type", Some(json!("stdio"))), ("command", val(&s["command"])), ("args", val(&s["args"])), ("env", ne(&s["env"]))]),
            http: |s, _| entry(vec![("type", Some(json!("http"))), ("url", val(&s["url"])), ("headers", ne(&s["headers"]))]),
        },
        "",
    );

    // --- Qwen Code (Gemini CLI fork)
    let qwen = json_agent(
        "qwen",
        "Qwen Code",
        "qwen",
        "https://github.com/QwenLM/qwen-code",
        Install { posix: None, powershell: None, npm: Some("npm install -g @qwen-code/qwen-code@latest") },
        (proj(".qwen/settings.json"), home(".qwen/settings.json")),
        (None, None),
        Style::Json {
            key: mcp_servers,
            stdio: |s, _| entry(vec![("command", val(&s["command"])), ("args", val(&s["args"])), ("env", ne(&s["env"]))]),
            http: |s, _| entry(vec![("httpUrl", val(&s["url"])), ("headers", ne(&s["headers"]))]),
        },
        "",
    );

    vec![claude, codex, opencode, agy, copilot, pi, cursor, qwen]
}

/// All supported coding agents, in display order.
pub fn agents() -> &'static [CodingAgent] {
    static R: OnceLock<Vec<CodingAgent>> = OnceLock::new();
    R.get_or_init(build)
}

pub fn by_id(id: &str) -> Option<&'static CodingAgent> {
    agents().iter().find(|a| a.id == id)
}
