//! `arachne chat`, and what every command that runs an agent shares.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arachne_agents::llm::LlmEvent;
use arachne_agents::permission_v2::{PermissionRequest, UserReply};
use arachne_agents::runtime::{AgentRuntime, Turn, TurnEnd};
use arachne_agents::{PermissionMode, ProviderService, SessionEventSink, SessionRunEvent};
use tokio::sync::mpsc;

use crate::app::ArachneApp;

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
#[clap(rename_all = "lower")]
pub enum Mode {
    /// Look, but change nothing.
    Plan,
    /// Ask before every change, command and outside tool.
    Ask,
    /// Work without asking.
    Build,
}

impl Mode {
    pub fn permission(self) -> PermissionMode {
        match self {
            Mode::Plan => PermissionMode::Plan,
            Mode::Ask | Mode::Build => PermissionMode::Build,
        }
    }
}

/// The provider and model to use: what the user names, else the first
/// provider that is set up.
pub fn model_choice(
    app: &ArachneApp,
    provider: Option<String>,
    model: Option<String>,
) -> Result<(String, String)> {
    let providers = ProviderService::new(app.data_dir.join("arachne.sqlite"));
    choose(&providers, provider, model).map_err(anyhow::Error::msg)
}

pub fn choose(
    providers: &ProviderService,
    provider: Option<String>,
    model: Option<String>,
) -> Result<(String, String), String> {
    let provider = match provider {
        Some(provider) => provider,
        None => {
            let connected = providers.connected();
            // The desktop app's choice comes first when it still works.
            let enabled = providers.get_enabled().map(|config| config.name);
            enabled
                .filter(|name| connected.contains(name))
                .or_else(|| connected.first().cloned())
                .ok_or("No provider is connected. Run `arachne provider login <provider>`.")?
        }
    };
    let config = providers
        .config_or_catalog(&provider)
        .ok_or_else(|| format!("unknown provider: {provider}"))?;
    let model = model.unwrap_or_else(|| match config.model.as_str() {
        "" | "default" => arachne_agents::llm::providers::catalog::catalog()
            .provider(&provider)
            .and_then(|entry| Some(entry.default_model()?.id.clone()))
            .unwrap_or_default(),
        saved => saved.to_string(),
    });
    if model.is_empty() {
        return Err(format!("name a model for {provider} with --model"));
    }
    Ok((provider, model))
}

pub fn new_session(
    app: &ArachneApp,
    directory: &Path,
    provider: String,
    model: String,
    worktree: bool,
) -> Result<String> {
    let project = app.project_for(directory)?;
    let directory = std::path::absolute(directory)?.to_string_lossy().into_owned();
    let sessions = &app.session_service;
    let created = match worktree {
        true => sessions.create_session(project.id, directory, provider, model),
        false => sessions.create_session_in_place(project.id, &directory, provider, model),
    };
    created.map_err(anyhow::Error::msg)
}

/// `arachne session stop` leaves this file for the process that runs the session.
pub fn stop_file(app: &ArachneApp, session_id: &str) -> PathBuf {
    app.data_dir.join("stop-requests").join(session_id)
}

/// Runs turns one after another and asks the user in the terminal.
pub struct Driver<'a> {
    app: &'a ArachneApp,
    tokio: tokio::runtime::Runtime,
    runtime: Arc<AgentRuntime>,
    questions: mpsc::UnboundedReceiver<PermissionRequest>,
}

impl<'a> Driver<'a> {
    pub fn new(app: &'a ArachneApp) -> Result<Self> {
        let (ask, questions) = mpsc::unbounded_channel();
        Ok(Self {
            tokio: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?,
            runtime: app.runtime(Arc::new(move |request| {
                let _ = ask.send(request);
            })),
            questions,
            app,
        })
    }

    pub fn turn(
        &mut self,
        session_id: &str,
        text: String,
        mode: Mode,
        events: SessionEventSink,
    ) -> Result<TurnEnd> {
        let stop = stop_file(self.app, session_id);
        let _ = std::fs::remove_file(&stop);
        let run = self.runtime.run(Turn {
            session_id: session_id.to_string(),
            text,
            mode: mode.permission(),
            ask_first: mode == Mode::Ask,
            is_quick: false,
            keeps_diff: true,
            servers: Default::default(),
            events,
        });
        let runtime = &self.runtime;
        let questions = &mut self.questions;
        let end = self.tokio.block_on(async {
            tokio::pin!(run);
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    end = &mut run => return end,
                    Some(request) = questions.recv() => {
                        let reply = ask_in_terminal(&request);
                        runtime.reply(&request.session_id, &request.id, reply);
                    }
                    _ = tick.tick() => {
                        if stop.exists() {
                            runtime.cancel(session_id);
                        }
                    }
                }
            }
        });
        let _ = std::fs::remove_file(&stop);
        end.map_err(anyhow::Error::msg)
    }
}

fn ask_in_terminal(request: &PermissionRequest) -> UserReply {
    let mut what = request.patterns.join(", ");
    if request.metadata.as_ref().is_some_and(|data| data["subagent"].is_string()) {
        what.push_str(" (asked by a subagent)");
    }
    if !std::io::stdin().is_terminal() {
        eprintln!("refused {}: {what} (use --mode build to allow it)", request.tool);
        return UserReply::Reject;
    }
    eprint!("\n{}: {what}\nAllow? [y]es, [a]lways, [n]o: ", request.tool);
    match read_line().as_deref().map(str::trim) {
        Some("y" | "yes") => UserReply::Once,
        Some("a" | "always") => UserReply::Always,
        _ => UserReply::Reject,
    }
}

/// `None` at the end of the input.
fn read_line() -> Option<String> {
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line),
    }
}

#[derive(Debug, clap::Args)]
pub struct Chat {
    /// Go on with this session.
    #[arg(long)]
    session: Option<String>,
    /// The folder to work in.
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long, short)]
    model: Option<String>,
    #[arg(long, value_enum, default_value_t = Mode::Ask)]
    mode: Mode,
}

const HELP: &str = "\
/model <provider> <model>  use another model
/mode <plan|ask|build>     look only, ask first, or work without asking
/tasks                     the subagents of this session
/exit                      leave; the session stays";

pub fn run(app: &mut ArachneApp, args: Chat) -> Result<()> {
    let app = &*app;
    let mut mode = args.mode;
    let id = match args.session {
        Some(id) => {
            let session = app.session_service.get_session(&id).map_err(anyhow::Error::msg)?;
            let session = session.with_context(|| format!("session not found: {id}"))?;
            if args.provider.is_some() || args.model.is_some() {
                let provider = args.provider.or(Some(session.provider));
                switch(app, &id, provider, args.model)?;
            }
            id
        }
        None => {
            let (provider, model) = model_choice(app, args.provider, args.model)?;
            eprintln!("{provider} / {model}");
            new_session(app, &args.dir, provider, model, false)?
        }
    };
    eprintln!("session {id}, /help for commands");
    let mut driver = Driver::new(app)?;
    loop {
        eprint!("\n> ");
        let Some(line) = read_line() else { return Ok(()) };
        let line = line.trim();
        let words: Vec<&str> = line.split_whitespace().collect();
        let outcome = match words.as_slice() {
            [] => Ok(()),
            ["/exit" | "/quit"] => return Ok(()),
            ["/help"] => {
                eprintln!("{HELP}");
                Ok(())
            }
            ["/mode", name] => match <Mode as clap::ValueEnum>::from_str(name, true) {
                Ok(new) => {
                    mode = new;
                    Ok(())
                }
                Err(_) => Err(anyhow::anyhow!("the modes are plan, ask and build")),
            },
            ["/tasks"] => driver.runtime.subagents(&id).map_err(anyhow::Error::msg).map(|all| {
                for subagent in all {
                    eprintln!("{} [{:?}] {}", subagent.id, subagent.state, subagent.description);
                }
            }),
            ["/model", provider, model] => {
                switch(app, &id, Some(provider.to_string()), Some(model.to_string()))
            }
            [command, ..] if command.starts_with('/') => {
                Err(anyhow::anyhow!("unknown command\n{HELP}"))
            }
            _ => driver
                .turn(&id, line.to_string(), mode, {
                    let main = id.clone();
                    Arc::new(move |event| show(&main, event))
                })
                .map(|end| {
                    println!();
                    if end == TurnEnd::Stopped {
                        eprintln!("stopped");
                    }
                }),
        };
        if let Err(error) = outcome {
            eprintln!("{error}");
        }
    }
}

fn switch(
    app: &ArachneApp,
    id: &str,
    provider: Option<String>,
    model: Option<String>,
) -> Result<()> {
    let (provider, model) = model_choice(app, provider, model)?;
    app.session_service
        .update_session_provider(id, &provider, &model)
        .map_err(anyhow::Error::msg)
}

fn show(main: &str, event: SessionRunEvent) {
    let SessionRunEvent::Llm { session_id, event, .. } = event else {
        return;
    };
    // Subagents would talk through each other.
    if session_id != main {
        return;
    }
    match event {
        LlmEvent::TextDelta { text, .. } => {
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
        LlmEvent::TextEnd { .. } => println!(),
        LlmEvent::ToolCall { name, input, .. } => {
            let input = input.to_string();
            let start: String = input.chars().take(120).collect();
            eprintln!("  · {name} {start}");
        }
        LlmEvent::ToolError { name, message, .. } => eprintln!("  · {name}: {message}"),
        _ => {}
    }
}
