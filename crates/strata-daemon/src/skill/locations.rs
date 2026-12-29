//! Physical global skill roots, relative to HOME. The skills CLI 1.13.1
//! discovery table maps many clients to .agents and lists their old global
//! roots separately. Keep those independent copies in scope too. Never
//! discover paths from project files, symlink targets or agent overrides.

use std::collections::BTreeSet;
use strata_types::Code;

use super::{Result, error};

pub(super) const CANONICAL: &str = "agents";

/// Each directory appears once. The id selects a physical location for an
/// explicit install and is also the key recorded in the state file.
pub(super) const ROOTS: &[(&str, &str)] = &[
    (CANONICAL, ".agents/skills"),
    ("claude-code", ".claude/skills"),
    ("cc-switch", ".cc-switch/skills"),
    ("gemini", ".gemini/config/skills"),
    ("gemini-cli", ".gemini/skills"),
    ("codex", ".codex/skills"),
    ("cursor", ".cursor/skills"),
    ("adal", ".adal/skills"),
    ("aider-desk", ".aider-desk/skills"),
    ("astrbot", ".astrbot/data/skills"),
    ("augment", ".augment/skills"),
    ("autohand-code", ".autohand/skills"),
    ("bob", ".bob/skills"),
    ("clawdbot", ".clawdbot/skills"),
    ("cline", ".cline/skills"),
    ("codearts-agent", ".codeartsdoer/skills"),
    ("codebuddy", ".codebuddy/skills"),
    ("codemaker", ".codemaker/skills"),
    ("codestudio", ".codestudio/skills"),
    ("command-code", ".commandcode/skills"),
    ("continue", ".continue/skills"),
    ("cortex", ".snowflake/cortex/skills"),
    ("crush", ".config/crush/skills"),
    ("deepagents", ".deepagents/agent/skills"),
    ("devin", ".config/devin/skills"),
    ("droid", ".factory/skills"),
    ("firebender", ".firebender/skills"),
    ("forgecode", ".forge/skills"),
    ("github-copilot", ".copilot/skills"),
    ("goose", ".config/goose/skills"),
    ("grok", ".grok/skills"),
    ("hermes-agent", ".hermes/skills"),
    ("inference-sh", ".inferencesh/skills"),
    ("jazz", ".jazz/skills"),
    ("junie", ".junie/skills"),
    ("kilo", ".kilo/skills"),
    ("kilocode", ".kilocode/skills"),
    ("kimchi", ".config/kimchi/harness/skills"),
    ("kiro-cli", ".kiro/skills"),
    ("kode", ".kode/skills"),
    ("lingma", ".lingma/skills"),
    ("mcpjam", ".mcpjam/skills"),
    ("minimax-code", ".minimax/skills"),
    ("mistral-vibe", ".vibe/skills"),
    ("moltbot", ".moltbot/skills"),
    ("moxby", ".moxby/skills"),
    ("mux", ".mux/skills"),
    ("neovate", ".neovate/skills"),
    ("ona", ".ona/skills"),
    ("openclaw", ".openclaw/skills"),
    ("opencode", ".config/opencode/skills"),
    ("openhands", ".openhands/skills"),
    ("pi", ".pi/agent/skills"),
    ("pochi", ".pochi/skills"),
    ("posit-assistant", ".posit/assistant/skills"),
    ("qoder", ".qoder/skills"),
    ("qoder-cn", ".qoder-cn/skills"),
    ("qwen-code", ".qwen/skills"),
    ("reasonix", ".reasonix/skills"),
    ("roo", ".roo/skills"),
    ("rovodev", ".rovodev/skills"),
    ("tabnine-cli", ".tabnine/agent/skills"),
    ("terramind", ".terramind/skills"),
    ("tinycloud", ".tinycloud/skills"),
    ("trae", ".trae/skills"),
    ("trae-cn", ".trae-cn/skills"),
    ("universal", ".config/agents/skills"),
    ("windsurf", ".codeium/windsurf/skills"),
    ("zcode", ".zcode/skills"),
    ("zencoder", ".zencoder/skills"),
];

pub(super) fn selected(agents: &[String]) -> Result<BTreeSet<&str>> {
    if agents.is_empty() {
        return Ok(BTreeSet::from([CANONICAL]));
    }
    agents
        .iter()
        .map(|name| {
            let id = match name.as_str() {
                "canonical" => CANONICAL,
                "claude" => "claude-code",
                "antigravity" => "gemini",
                name => name,
            };
            if ROOTS.iter().any(|&(known, _)| known == id) {
                Ok(id)
            } else {
                Err(error(
                    Code::InvalidInput,
                    "skill_agent",
                    "Unknown skill agent. See git-strata skill status for the location ids.",
                ))
            }
        })
        .collect()
}
