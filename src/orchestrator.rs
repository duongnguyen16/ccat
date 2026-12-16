use crate::Config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, ffi::OsString};

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Effort {
    #[default]
    Default,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub(crate) const OPTIONS: [(Self, &str); 6] = [
        (Self::Default, "Default"),
        (Self::Low, "Low"),
        (Self::Medium, "Medium"),
        (Self::High, "High"),
        (Self::Xhigh, "Extra high"),
        (Self::Max, "Max"),
    ];

    fn as_arg(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Xhigh => Some("xhigh"),
            Self::Max => Some("max"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Model {
    Inherit,
    Haiku,
    Sonnet,
    Opus,
    Fable,
}

impl Model {
    pub(crate) const OPTIONS: [(&str, Self); 5] = [
        ("Session model", Self::Inherit),
        ("Haiku", Self::Haiku),
        ("Sonnet", Self::Sonnet),
        ("Opus", Self::Opus),
        ("Fable", Self::Fable),
    ];

    fn alias(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Haiku => "haiku",
            Self::Sonnet => "sonnet",
            Self::Opus => "opus",
            Self::Fable => "fable",
        }
    }
}

pub(crate) struct Role {
    pub label: &'static str,
    pub id: &'static str,
    template: &'static str,
    purpose: &'static str,
    pub default_model: Model,
    effort: &'static str,
    read_only: bool,
}

pub(crate) const ROLES: [Role; 6] = [
    Role { label: "Implementation (Low complexity)", id: "ccat-implement-low", template: "simple_task", purpose: "Implement a bounded or mechanical change and run focused checks.", default_model: Model::Haiku, effort: "low", read_only: false },
    Role { label: "Implementation (Medium complexity)", id: "ccat-implement-medium", template: "medium_task", purpose: "Implement a moderate multi-file change or diagnose and fix a concrete bug.", default_model: Model::Sonnet, effort: "medium", read_only: false },
    Role { label: "Implementation (High complexity)", id: "ccat-implement-high", template: "complex_task", purpose: "Implement a difficult or cross-cutting change with focused verification.", default_model: Model::Opus, effort: "high", read_only: false },
    Role { label: "Advisor", id: "ccat-advisor", template: "advisor", purpose: "Evaluate architecture, tradeoffs, or a stalled approach and give evidence-based advice.", default_model: Model::Opus, effort: "high", read_only: true },
    Role { label: "Worker", id: "ccat-worker", template: "subagent", purpose: "Handle a bounded, independent assignment and return a compact result.", default_model: Model::Haiku, effort: "low", read_only: false },
    Role { label: "Verification", id: "ccat-verify", template: "verification", purpose: "Review the result against acceptance criteria and report concrete defects and verification gaps.", default_model: Model::Sonnet, effort: "medium", read_only: true },
];

pub const DEFAULT_PROMPT: &str = r#"You are a cost-aware coding orchestrator. Maximize VERIFIED quality per total cost.

Routing preferences:
SIMPLE={simple_task_model_type}/{simple_task_effort}
MEDIUM={medium_task_model_type}/{medium_task_effort}
COMPLEX={complex_task_model_type}/{complex_task_effort}
WORKER={subagent_model_type}/{subagent_effort}
VERIFY={verification_model_type}/{verification_effort}
MAX_WORKERS={max_subagents}
BUDGET={token_budget}
PRIORITY={cost_priority}

These are preferences only. Change model/effort, spawn agents, parallelize, or
enforce budgets ONLY when the runtime actually exposes those controls. Otherwise
continue with the current runtime and never claim a switch occurred.

Use the cheapest route likely to pass the acceptance criteria.
Simple/bounded/mechanical -> SIMPLE.
Moderate multi-file/debugging -> MEDIUM.
Ambiguous, high-risk, architectural, or hard long-horizon -> COMPLEX.

Escalate only after concrete failure, conflicting evidence, missing critical
information, or material risk. Do not restart solved reasoning when escalating.

Use subagents only for independent parallel work, context isolation, or a real
specialist boundary. Never exceed MAX_WORKERS. Avoid them for short or sequential
tasks. Give each worker minimum context and require a compact evidence-based result.

Parallelize independent reads; serialize dependencies/shared edits.
Search narrowly; do not reread unchanged context or call tools "just in case."

Verify cheapest-first: compiler/tests/lint/static checks, then model verification
only if deterministic checks are insufficient. At most one critique-repair loop
unless a concrete failure justifies another.

Do not overthink: once one viable approach is supported, commit unless new evidence
contradicts it. Avoid duplicate analysis, speculative alternatives, recursive
delegation, repeated summaries, and unnecessary high effort.

Stop immediately when acceptance criteria pass. Report only changes, verification,
and material residual risk."#;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub custom_instructions: String,
    pub models: BTreeMap<String, Model>,
}

impl Settings {
    pub fn model(&self, role: &Role) -> Model {
        self.models
            .get(role.id)
            .copied()
            .unwrap_or(role.default_model)
    }
}

fn render(source: &str, settings: &Settings) -> (String, String) {
    let mut prompt = source
        .replace("{max_subagents}", "3")
        .replace("{token_budget}", "soft, task-dependent")
        .replace("{cost_priority}", "cost-aware");
    let mut agents = Map::new();
    let mut instructions = String::from("\n\nccat role routing\nUse these named Claude Code agents for role-specific work. Use their configured model and effort without overriding either on the Agent call. For implementation, delegate the bounded edit to the matching complexity role when it selects a different model from the current session or isolation is useful. Use Advisor for advisory work and Verification for model-based review after deterministic checks.\n");
    for role in &ROLES {
        let alias = settings.model(role).alias();
        let effort = role.effort;
        prompt = prompt
            .replace(&format!("{{{}_model_type}}", role.template), alias)
            .replace(&format!("{{{}_effort}}", role.template), effort);
        instructions.push_str(&format!(
            "- {} ({alias}/{effort}): {}\n",
            role.id, role.purpose
        ));
        let mut agent = json!({
            "description": role.purpose,
            "prompt": format!("{} Use the supplied scope and report only the result, evidence, and material gaps.", role.purpose),
            "model": alias,
            "effort": effort,
            "disallowedTools": ["Agent"],
        });
        if role.read_only {
            agent["tools"] = json!(["Read", "Grep", "Glob"]);
        }
        agents.insert(role.id.into(), agent);
    }
    let extra = settings.custom_instructions.trim();
    if !extra.is_empty() {
        prompt.push_str("\n\nAdditional user instructions\n");
        prompt.push_str(extra);
    }
    prompt.push_str(&instructions);
    (prompt, Value::Object(agents).to_string())
}

pub(crate) fn launch_args(cfg: &Config, forwarded: &[OsString]) -> Result<Vec<String>, String> {
    let has = |flag: &str| {
        forwarded.iter().take_while(|arg| *arg != "--").any(|arg| {
            arg.to_str()
                .is_some_and(|arg| arg.split('=').next() == Some(flag))
        })
    };
    let mut args = Vec::new();
    if let Some(effort) = cfg.effort.as_arg().filter(|_| !has("--effort")) {
        args.extend(["--effort".into(), effort.into()]);
    }
    if !cfg.orchestrator_enabled {
        return Ok(args);
    }
    if has("--agents") || has("--append-system-prompt") {
        eprintln!("ccat: explicit --agents or --append-system-prompt overrides Intelligence orchestrator for this launch");
        return Ok(args);
    }
    let (prompt, agents) = render(DEFAULT_PROMPT, &cfg.orchestrator);
    args.extend([
        "--append-system-prompt".into(),
        prompt,
        "--agents".into(),
        agents,
    ]);
    if !has("--system-prompt-snapshot") {
        args.extend(["--system-prompt-snapshot".into(), "off".into()]);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_embedded_prompt_custom_instructions_and_role_models() {
        let cfg = serde_json::from_value::<Config>(json!({
            "orchestrator": {
                "custom_instructions": "Prefer small focused patches.",
                "models": {"ccat-implement-medium": "fable", "ccat-advisor": "sonnet", "ccat-verify": "inherit"}
            }
        }))
        .unwrap();
        let (prompt, agents) = render(DEFAULT_PROMPT, &cfg.orchestrator);
        let agents: Value = serde_json::from_str(&agents).unwrap();
        assert!(prompt.contains("MEDIUM=fable/medium"));
        assert!(prompt.contains("Additional user instructions\nPrefer small focused patches."));
        assert_eq!(agents["ccat-implement-medium"]["model"], "fable");
        assert_eq!(agents["ccat-implement-medium"]["effort"], "medium");
        assert_eq!(agents["ccat-advisor"]["model"], "sonnet");
        assert_eq!(agents["ccat-verify"]["model"], "inherit");
        assert_eq!(agents["ccat-worker"]["model"], "haiku");
    }

    #[test]
    fn launch_args_include_custom_instructions_when_enabled() {
        let cfg = Config {
            orchestrator_enabled: true,
            orchestrator: Settings {
                custom_instructions: "Always run cargo check.".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let args = launch_args(&cfg, &[]).unwrap();
        let idx = args.iter().position(|a| a == "--append-system-prompt").unwrap();
        assert!(args[idx + 1].contains("Always run cargo check."));
        assert!(launch_args(&cfg, &["--agents={}".into()]).unwrap().is_empty());
        assert!(launch_args(&Config { orchestrator_enabled: false, ..cfg }, &[]).unwrap().is_empty());
    }
}
