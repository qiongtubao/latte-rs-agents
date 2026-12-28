//! `latte-agent config` — show or modify configuration.

use std::collections::BTreeSet;

use clap::{Args, Subcommand};
use latte_agent_core::{model_resolver::ModelTier, workflow::load_workflow};

use super::config_layer::CliOverrides;

type AnyResult = Result<(), Box<dyn std::error::Error>>;
/// Show or modify configuration.
#[derive(Args, Debug)]
pub struct ConfigCmd {
    #[command(subcommand)]
    pub action: ConfigAction,
}

#[derive(Subcommand, Debug)]
enum ConfigAction {
    /// Show current configuration.
    Show(ConfigShow),
    /// Check configured role model chains offline. Defaults to all roles.
    Check(ConfigCheck),
}

#[derive(Args, Debug)]
struct ConfigShow {
    /// Path to agents config (file or directory).
    #[arg(long, default_value = ".latte/agents.d")]
    pub agents_config: String,

    /// Path to models config.
    #[arg(long, default_value = ".latte/models.d")]
    pub models_config: String,

    /// Path to discussion workflows (file or directory).
    #[arg(long, default_value = ".latte/workflows.d")]
    pub discussion_config: String,
}

impl ConfigCmd {
    pub async fn run(&self) -> AnyResult {
        match &self.action {
            ConfigAction::Show(show) => show.run().await,
            ConfigAction::Check(check) => check.run(),
        }
    }
}
#[derive(Args, Debug)]
struct ConfigCheck {
    /// Include declared speakers of this workflow and its nested workflows.
    #[arg(long = "workflow", value_name = "NAME")]
    workflows: Vec<String>,
    /// Include a role by ID. Repeat or separate IDs with commas.
    #[arg(long = "role", value_name = "ID", value_delimiter = ',')]
    roles: Vec<String>,
    #[arg(long, default_value = ".latte/agents.d")]
    agents_config: String,
    #[arg(long, default_value = ".latte/models.d")]
    models_config: String,
}

impl ConfigCheck {
    fn run(&self) -> AnyResult {
        let cwd = std::env::current_dir()?;
        let mut roles: BTreeSet<_> = self.roles.iter().cloned().collect();
        let mut pending = self.workflows.clone();
        let mut seen = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let workflow = load_workflow(&name, &cwd)?;
            roles.extend(workflow.speaker_roles());
            pending.extend(workflow.steps.into_iter().filter_map(|step| step.workflow));
        }

        let resolved = super::config_layer::load_for_check(
            Some(&self.agents_config),
            Some(&self.models_config),
            CliOverrides::default(),
        )?;
        if self.workflows.is_empty() && self.roles.is_empty() {
            roles.extend(resolved.config.roles.keys().cloned());
            if roles.is_empty() {
                return Err("no configured roles found".into());
            }
        }

        let mut failed = 0;
        for id in &roles {
            let Some((chain, tier)) = resolved.resolver.role_model_assignment(id) else {
                eprintln!("{id}: unknown role");
                failed += 1;
                continue;
            };
            match resolved
                .resolver
                .resolve_chain(id, tier.unwrap_or(ModelTier::Standard), &chain)
            {
                Ok(models) => {
                    let ids = models.into_iter().map(|m| m.id).collect::<Vec<_>>();
                    println!("{id} -> {}", ids.join(" -> "));
                }
                Err(error) => {
                    failed += 1;
                    eprintln!("{id}: {error}");
                    if let Some(paths) = resolved.sources.role_files.get(id) {
                        eprintln!("  {}", paths.join(", "));
                    }
                }
            }
        }
        if failed > 0 {
            return Err(format!(
                "{failed} of {} roles could not resolve a model",
                roles.len()
            )
            .into());
        }
        println!("{} roles resolved (offline)", roles.len());
        Ok(())
    }
}

impl ConfigShow {
    async fn run(&self) -> AnyResult {
        println!("=== Configuration ===\n");

        // Three-layer merge: global (~/.latte/) ← project (CLI flags) ← CLI overrides.
        let resolved = super::config_layer::load(
            Some(&self.agents_config),
            Some(&self.models_config),
            CliOverrides::default(),
        )?;
        if resolved.sources.global.is_empty() {
            println!(
                "  (none found; checked ~/.latte/models.{{yaml,toml}} and ~/.latte/models.d/)"
            );
        } else {
            for src in &resolved.sources.global {
                println!("  {}", src);
            }
        }

        println!("\n[Project: agents @ {}]", self.agents_config);
        match std::fs::metadata(&self.agents_config) {
            Ok(m) => println!("  loaded ({} bytes)", m.len()),
            Err(_) => println!("  (not present)"),
        }

        println!("\n[Project: models @ {}]", self.models_config);
        match std::fs::metadata(&self.models_config) {
            Ok(m) => println!("  loaded ({} bytes)", m.len()),
            Err(_) => println!("  (not present)"),
        }

        println!("\n[Discussion: {}]", self.discussion_config);
        match std::fs::metadata(&self.discussion_config) {
            Ok(m) => println!("  loaded ({} bytes)", m.len()),
            Err(_) => println!("  (not present)"),
        }
        println!(
            "\n[Merged model catalog: {} models]",
            resolved.config.models.models.len()
        );
        for m in &resolved.config.models.models {
            let key = classify_key(&m.api_key);
            println!(
                "  {:<35} provider={} base_url={} api_key={}",
                m.name, m.provider, m.base_url, key
            );
        }

        if !resolved.sources.cli_overrides.is_empty() {
            println!("\n[CLI overrides]");
            for o in &resolved.sources.cli_overrides {
                println!("  {}", o);
            }
        }

        Ok(())
    }
}

/// Three-state display for an api_key: empty, unresolved `${VAR}` placeholder,
/// or a real (redacted) value.
fn classify_key(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        "<empty>".to_string()
    } else if t.starts_with("${") {
        format!("<placeholder:{}>", t)
    } else if t.len() <= 8 {
        "***".to_string()
    } else {
        format!("{}***{}", &t[..4], &t[t.len() - 2..])
    }
}
