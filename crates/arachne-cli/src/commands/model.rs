//! `arachne provider …` and `arachne models`.

use std::io::{IsTerminal, Read};
use std::time::Duration;

use anyhow::{Context, Result};
use arachne_agents::llm::providers::catalog::{
    catalog, refresh_catalog, refresh_catalog_if_old, save_provider_setting, CatalogProvider,
    ModelEntry, ProviderEntry, ADDRESS_SETTING,
};
use arachne_agents::{ProviderAuthFieldType, ProviderService};
use clap::Subcommand;
use serde_json::{json, Value};

use crate::app::ArachneApp;
use crate::output::{self, table, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum ProviderCommand {
    /// List your providers, or all that Arachne knows.
    Ls {
        #[arg(long)]
        all: bool,
    },
    /// Save a provider's key. Asks for it, or reads it from standard input.
    Login { provider: String },
    /// Forget a provider's key.
    Logout { provider: String },
    /// Save a detail besides the key, such as `CLOUDFLARE_ACCOUNT_ID`.
    /// Without a value it is removed.
    Set {
        provider: String,
        name: String,
        #[arg(default_value = "")]
        value: String,
    },
}

#[derive(Debug, clap::Args)]
pub struct Models {
    /// Only this provider's, connected or not.
    provider: Option<String>,
    /// Fetch the list of providers and models again first.
    #[arg(long)]
    refresh: bool,
}

fn service(app: &ArachneApp) -> std::sync::Arc<ProviderService> {
    ProviderService::new(app.data_dir.join("arachne.sqlite"))
}

pub fn dispatch(cmd: ProviderCommand, app: &mut ArachneApp, format: OutputFormat) -> Result<()> {
    let providers = service(app);
    match cmd {
        ProviderCommand::Ls { all } => run_ls(&providers, all, format),
        ProviderCommand::Login { provider } => login(&providers, &provider),
        ProviderCommand::Logout { provider } => {
            known(&provider)?;
            providers
                .update_auth_settings(&provider, ProviderAuthFieldType::ApiKey, None)
                .map_err(anyhow::Error::msg)?;
            println!("signed out of {provider}");
            Ok(())
        }
        ProviderCommand::Set { provider, name, value } => {
            let entry = known(&provider)?;
            let names = entry.setting_names(&provider);
            anyhow::ensure!(
                names.contains(&name.as_str()) || is_extra(&provider, &name),
                "{provider} has no setting {name}; it has: {}",
                names.join(", ")
            );
            save_provider_setting(&provider, &name, &value).map_err(anyhow::Error::msg)
        }
    }
}

/// Settings that have a default, so sign-in does not ask for them.
fn is_extra(provider: &str, name: &str) -> bool {
    name == ADDRESS_SETTING || matches!(
        (provider, name),
        ("cloudflare-ai-gateway", "CLOUDFLARE_GATEWAY_ID")
            | ("watsonx" | "ibm-watsonx", "WATSONX_AI_BASE_URL")
            | ("sap-ai-core", "AICORE_RESOURCE_GROUP" | "AICORE_DEPLOYMENT_ID")
    )
}

fn known(provider: &str) -> Result<ProviderEntry> {
    catalog().provider(provider).cloned().with_context(|| {
        format!("unknown provider: {provider}; see `arachne provider ls --all`")
    })
}

fn run_ls(providers: &ProviderService, all: bool, format: OutputFormat) -> Result<()> {
    let connected = providers.connected();
    let list = catalog();
    let shown = list
        .providers()
        .map(|(id, entry)| (id, entry, connected.iter().any(|name| name == id)))
        .filter(|(_, _, connected)| all || *connected);
    if matches!(format, OutputFormat::Json) {
        let rows: Vec<Value> = shown
            .map(|(id, entry, connected)| {
                json!({
                    "id": id,
                    "name": entry.name,
                    "connected": connected,
                    "local": entry.is_local(),
                    "keyOptional": entry.key_is_optional(id),
                    "settings": entry.setting_names(id),
                    "doc": entry.doc,
                    "models": entry.models.len(),
                })
            })
            .collect();
        return output::print(format, &rows);
    }
    let rows = shown
        .map(|(id, entry, connected)| {
            let state = if connected { "connected" } else { "" };
            vec![id.into(), entry.name.clone(), entry.models.len().to_string(), state.into()]
        })
        .collect();
    output::print_str(&table(&["ID", "NAME", "MODELS", ""], rows));
    Ok(())
}

fn login(providers: &ProviderService, provider: &str) -> Result<()> {
    let entry = known(provider)?;
    let key = if std::io::stdin().is_terminal() {
        for name in entry.setting_names(provider) {
            eprint!("{name}: ");
            let mut value = String::new();
            std::io::stdin().read_line(&mut value)?;
            save_provider_setting(provider, name, &value).map_err(anyhow::Error::msg)?;
        }
        rpassword::prompt_password(format!("{} key (stays hidden): ", entry.name))?
    } else {
        let mut key = String::new();
        std::io::stdin().take(1 << 16).read_to_string(&mut key)?;
        key
    };
    let key = key.trim();
    if key.is_empty() {
        anyhow::ensure!(entry.key_is_optional(provider), "no key was given");
        if !entry.is_local() {
            println!("{} works without a key", entry.name);
            return Ok(());
        }
        let config = providers.config_or_catalog(provider).context("not a known server")?;
        let server = CatalogProvider::from_config(&config).context("not a known server")?;
        let models = tokio()?.block_on(server.fetch_models()).map_err(|problem| {
            anyhow::anyhow!("{} does not answer. Start it, then try again. ({problem})", entry.name)
        })?;
        anyhow::ensure!(!models.is_empty(), "{} runs, but has no models yet", entry.name);
        println!("connected to {}, which has {} models", entry.name, models.len());
        return Ok(());
    }
    providers
        .update_auth_settings(provider, ProviderAuthFieldType::ApiKey, Some(key.to_string()))
        .map_err(anyhow::Error::msg)?;
    let config = providers.config_or_catalog(provider).context("the key was not saved")?;
    let connection = CatalogProvider::from_config(&config).context("the key was not saved")?;
    let answer = match connection.check() {
        Ok(()) => tokio()?.block_on(connection.fetch_models()),
        Err(missing) => Err(missing),
    };
    match answer {
        Ok(_) => println!("connected to {}", entry.name),
        Err(problem) if ["(400)", "(401)", "(403)"].iter().any(|code| problem.contains(code)) => {
            anyhow::bail!("saved the key, but {problem}")
        }
        Err(problem) => println!("saved the key for {}, but could not check it: {problem}", entry.name),
    }
    Ok(())
}

fn tokio() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

pub fn run_models(app: &mut ArachneApp, args: Models, format: OutputFormat) -> Result<()> {
    let providers = service(app);
    let tokio = tokio()?;
    tokio.block_on(async {
        if args.refresh {
            refresh_catalog().await.map_err(anyhow::Error::msg)?;
        } else {
            // The built-in list is good enough when the network is slow.
            let _ = tokio::time::timeout(Duration::from_secs(5), refresh_catalog_if_old()).await;
        }
        anyhow::Ok(())
    })?;
    let list = catalog();
    let connected = providers.connected();
    let ids: Vec<String> = match &args.provider {
        Some(provider) => {
            known(provider)?;
            vec![provider.clone()]
        }
        None => {
            let local = list.providers().filter(|(_, entry)| entry.is_local());
            let local = local.map(|(id, _)| id.to_string());
            let mut ids = connected.clone();
            ids.extend(local.filter(|id| !connected.contains(id)));
            ids
        }
    };

    let mut rows = Vec::new();
    // Only a local server itself knows what it has.
    let asked: Vec<_> = ids
        .iter()
        .filter_map(|id| {
            let entry = list.provider(id)?;
            let provider = (entry.is_local() || entry.models.is_empty())
                .then(|| CatalogProvider::from_config(&providers.config_or_catalog(id)?))
                .flatten();
            let id = id.clone();
            Some(tokio.spawn(async move {
                let models = match provider {
                    Some(provider) => {
                        let wait = Duration::from_millis(1500);
                        tokio::time::timeout(wait, provider.fetch_models()).await.ok()?.ok()
                    }
                    None => None,
                };
                Some((id, models?))
            }))
        })
        .collect();
    let answers: Vec<(String, Vec<String>)> = tokio.block_on(async {
        let mut answers = Vec::new();
        for task in asked {
            answers.extend(task.await.ok().flatten());
        }
        answers
    });
    for id in &ids {
        let Some(entry) = list.provider(id) else { continue };
        let row = |model: &str, name: &str, known: Option<&ModelEntry>| {
            json!({
                "provider": id,
                "providerName": entry.name,
                "id": model,
                "name": name,
                "context": known.map_or(0, |known| known.context),
                "sees": known.is_some_and(|known| known.sees),
                "reasoning": known.is_some_and(|known| known.reasoning),
                "canBeQuick": known.is_some_and(ModelEntry::can_be_quick),
            })
        };
        if let Some((_, found)) = answers.iter().find(|(name, _)| name == id) {
            rows.extend(found.iter().map(|model| row(model, model, None)));
        } else if !entry.is_local() {
            rows.extend(
                entry.models.iter().map(|model| row(&model.id, &model.name, Some(model))),
            );
        }
    }
    if matches!(format, OutputFormat::Json) {
        return output::print(format, &rows);
    }
    let text = |row: &Value, key: &str| row[key].as_str().unwrap_or_default().to_string();
    let rows = rows
        .iter()
        .map(|row| vec![text(row, "provider"), text(row, "id"), row["context"].to_string()])
        .collect();
    output::print_str(&table(&["PROVIDER", "MODEL", "CONTEXT"], rows));
    Ok(())
}
