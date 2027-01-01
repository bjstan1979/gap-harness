mod acp;
mod agent;
mod config;
mod gap;
mod headless;
mod model_default;
mod provider;
mod supervisor;
mod tui;
#[cfg(windows)]
mod windows_portable;
#[cfg(windows)]
mod windows_terminal;

use agent::runner::AgentRuntime;
use agent::session::SessionStore;
use anyhow::Result;
use clap::Parser;
use provider::ProviderClient;
use provider::auth_store::AuthStore;
use provider::types::ProviderKind;
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "gap-harness",
    version,
    group = clap::ArgGroup::new("single_turn").args(["prompt", "recover"]),
    about = "Minimal Rust coding-agent harness with native pi-gap discipline"
)]
struct Cli {
    /// Linux: restrict shell and native file tool writes to the working directory
    #[arg(long,value_parser=["workspace-write"])]
    sandbox: Option<String>,

    /// Print startup configuration sources as JSON without credentials or paths
    #[arg(long, exclusive = true)]
    config_sources: bool,

    /// Start the interactive interface with this message
    #[arg(value_name = "MESSAGE", conflicts_with_all = ["prompt", "recover", "acp", "prune", "login", "list_models", "supervise"])]
    message: Option<String>,

    #[cfg(windows)]
    #[arg(long, hide = true)]
    terminal_handoff: Option<uuid::Uuid>,
    #[arg(long, hide = true)]
    job_worker: Option<std::path::PathBuf>,
    #[cfg(windows)]
    #[arg(long, hide = true)]
    job_worker_args: Option<String>,
    #[cfg(windows)]
    #[arg(long, hide = true)]
    job_worker_cmd: Option<String>,
    #[cfg(windows)]
    #[arg(long, hide = true)]
    job_worker_timeout: Option<u64>,
    #[cfg(windows)]
    #[arg(long, hide = true)]
    job_worker_root: Option<String>,
    /// Optional initial long-term goal (inline text or file path)
    #[arg(long = "gap-goal")]
    gap_goal: Option<String>,

    /// Provider to use (codebuddy, codex, or custom for the endpoints in providers.json)
    #[arg(short = 'P', long)]
    provider: Option<String>,

    /// Model ID override
    #[arg(short, long)]
    model: Option<String>,

    /// Initial reasoning effort override (off, minimal, low, medium, high, xhigh, max, Codex ultra/persistent/default)
    #[arg(long, value_parser = parse_effort)]
    effort: Option<String>,

    /// Wall-clock timeout in seconds for headless (-p / --recover) runs
    #[arg(long)]
    timeout: Option<u64>,

    /// Maximum LLM requests allowed in a single headless turn
    #[arg(long = "max-requests")]
    max_requests: Option<u64>,

    /// Answer a headless prompt without offering or executing model tools
    #[arg(long, requires = "prompt", conflicts_with_all = ["supervise","stay","recover"])]
    no_tools: bool,

    /// Working directory override
    #[arg(short = 'C', long)]
    cwd: Option<std::path::PathBuf>,

    /// Resume the most recent session for this workspace
    #[arg(short = 'c', long = "continue")]
    continue_session: bool,

    /// Open or create a specific session ID (useful for multi-turn subagents)
    #[arg(long = "session")]
    session_id: Option<String>,

    /// Keep a headless run going across crashes and long network outages
    #[arg(long, conflicts_with_all = ["continue_session","acp","login","list_models"])]
    supervise: bool,

    /// Resume a crashed or transport-interrupted run without repeating its tools
    #[arg(long, requires = "session_id", conflicts_with_all = ["prompt", "gap_goal", "acp", "continue_session"])]
    recover: bool,

    /// Without a terminal: stay after the turn and wake the agent for its alarms
    /// and finished background jobs, until none are left. Alone with --session or
    /// -c it only waits
    #[arg(long, conflicts_with_all = ["acp", "login", "list_models", "prune", "message"])]
    stay: bool,

    /// Run a single non-interactive prompt and exit; `-` reads it from stdin
    #[arg(short = 'p', long)]
    prompt: Option<String>,

    /// The supervisor already resolved `-` into the literal prompt.
    #[arg(long, hide = true, requires = "prompt")]
    literal_prompt: bool,

    /// Emit newline-delimited JSON (JSONL) events in -p headless mode
    #[arg(long = "json")]
    json_output: bool,

    /// With --json, emit only the final `done` event (no progress stream)
    #[arg(long, requires_all = ["json_output", "single_turn"],
          conflicts_with_all = ["stay", "acp", "login", "list_models", "prune", "job_worker"])]
    result_only: bool,

    /// Run as an Agent Client Protocol (ACP) JSON-RPC 2.0 server over stdio
    #[arg(long = "acp")]
    acp: bool,

    /// Delete expired finished background job logs, then exit
    #[arg(long, conflicts_with_all = ["prompt", "recover", "acp", "login", "list_models", "supervise", "stay", "message", "job_worker"])]
    prune: bool,

    /// List available models for the selected provider and exit
    #[arg(long)]
    list_models: bool,

    /// Run OAuth login flow (codebuddy | codex | codex-device) and exit
    #[arg(long)]
    login: Option<String>,

    /// Load an explicit plugin directory or plugin.json for this run (repeatable)
    #[arg(long = "plugin", value_name = "PATH", conflicts_with = "no_plugins")]
    plugins: Vec<std::path::PathBuf>,

    /// Disable all user plugins for this run (safe mode)
    #[arg(long = "no-plugins")]
    no_plugins: bool,
}

fn parse_effort(raw: &str) -> std::result::Result<String, String> {
    let level = raw.trim().to_ascii_lowercase();
    if level.is_empty() {
        return Err("expected a thinking level".into());
    }
    // Validate against the selected provider and model after resolving defaults.
    Ok(level)
}

fn main() -> Result<()> {
    #[cfg(windows)]
    windows_portable::initialize()?;
    let cli = Cli::parse();
    if cli.config_sources {
        println!("{}", serde_json::to_string_pretty(&config::sources()?)?);
        return Ok(());
    }
    #[cfg(windows)]
    if windows_terminal::handoff(cli.terminal_handoff) {
        return Ok(());
    }
    let json_failure =
        cli.json_output && (cli.supervise || cli.prompt.is_some() || cli.recover || cli.stay);
    let session = cli.session_id.clone();
    let result = run(cli);
    // Once a turn starts, headless::run emits its own verdict and exits
    // with a code. Errors returned here occur before the turn starts.
    if json_failure && let Err(err) = &result {
        headless::startup_failure(session.as_deref(), err);
    }
    result
}

#[tokio::main]
async fn run(mut cli: Cli) -> Result<()> {
    agent::sandbox::init(
        cli.cwd.as_deref().unwrap_or(std::path::Path::new(".")),
        cli.sandbox.is_some(),
    )?;
    agent::secrets::refresh();
    if let Some(path) = cli.job_worker {
        #[cfg(windows)]
        if let Some(command) = cli.job_worker_cmd {
            return agent::jobs::worker_inline(
                &path,
                command,
                cli.job_worker_timeout.unwrap_or(86_400),
                cli.job_worker_root.unwrap_or_default(),
            )
            .await;
        }
        return agent::jobs::worker(
            &path,
            #[cfg(windows)]
            cli.job_worker_args,
            #[cfg(windows)]
            None,
        )
        .await;
    }
    if cli.prune {
        println!("{}", agent::storage::prune_now()?);
        return Ok(());
    }
    if !cli.literal_prompt && cli.prompt.as_deref() == Some("-") {
        use std::io::Read;
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        anyhow::ensure!(!text.trim().is_empty(), "No prompt on stdin");
        cli.prompt = Some(text);
    }
    let cwd = match cli.cwd.clone() {
        Some(p) => p,
        None => std::env::current_dir()?,
    };
    #[cfg(windows)]
    let cwd = crate::agent::win32_job::strip_verbatim_prefix(cwd);
    let auth_store = AuthStore::default_path()?;

    if let Some(target) = cli.login.as_deref() {
        return run_cli_login(target, auth_store).await;
    }

    let saved = model_default::ModelDefault::load().unwrap_or_else(|e| {
        eprintln!("Ignoring saved model: {e:#}");
        None
    });
    let wanted = cli
        .provider
        .as_deref()
        .map(|raw| {
            ProviderKind::parse(raw).ok_or_else(|| {
                anyhow::anyhow!("Unknown provider '{raw}'. Use 'codebuddy', 'codex' or 'custom'.")
            })
        })
        .transpose()?;
    // A resumed session goes on with its own model unless told otherwise.
    let startup_session = if cli.model.is_none() {
        // A successful read can also be used to initialize the runtime. Let the
        // normal open path report errors (or create a missing named session).
        match cli.session_id.as_deref() {
            Some(id) => SessionStore::find_by_id_or_prefix(&cwd, id)
                .ok()
                .flatten()
                .and_then(|path| SessionStore::open_at(path).ok()),
            None if cli.continue_session => SessionStore::latest_for_cwd(&cwd).ok().flatten(),
            None => None,
        }
    } else {
        None
    };
    let recorded = startup_session
        .as_ref()
        .and_then(SessionStore::last_model)
        .filter(|(kind, _)| wanted.is_none_or(|w| w == *kind))
        .map(|(kind, model)| (kind, model.to_owned()));
    let (recorded, unavailable) = match recorded {
        Some((kind, model)) if provider::is_available(kind, &model, &auth_store) => {
            (Some((kind, model)), None)
        }
        other => (None, other),
    };
    let provider_kind = match (wanted.or(recorded.as_ref().map(|(kind, _)| *kind)), &saved) {
        (Some(kind), _) => kind,
        (None, Some(default)) => default.provider,
        (None, None) => {
            // Codex stays the fallback, because it can still be logged in to.
            [
                ProviderKind::CodeBuddy,
                ProviderKind::Codex,
                ProviderKind::Custom,
            ]
            .into_iter()
            .find(|&kind| provider::has_credentials(kind, &auth_store))
            .unwrap_or(ProviderKind::Codex)
        }
    };

    let model = cli
        .model
        .clone()
        .or(recorded.map(|(_, model)| model))
        .unwrap_or_else(|| {
            model_default::ModelDefault::for_provider(saved.as_ref(), provider_kind)
        });

    let notice = unavailable.map(|(kind, last)| {
        format!(
            "This session last used {}/{last}, which is not available. Continuing with {}/{model}.",
            kind.as_str(),
            provider_kind.as_str()
        )
    });
    // The interface can still ask; everything else needs to know now.
    let unattended = cli.supervise || cli.acp || cli.prompt.is_some() || cli.recover || cli.stay;
    if let Some(text) = notice.as_deref().filter(|_| unattended) {
        headless::note(text);
    }
    if unattended
        && !cli.list_models
        && provider_kind == ProviderKind::Custom
        && model.trim().is_empty()
    {
        provider::custom::Config::load()?;
        anyhow::bail!(
            "No default custom model. Pass -m <endpoint>/<model>; --list-models shows them."
        );
    }

    if let Some(level) = cli.effort.as_deref() {
        anyhow::ensure!(
            model_default::is_valid_thinking_level(provider_kind, &model, level),
            "Unsupported thinking level {level} for {model}"
        );
    }
    if cli.supervise {
        let only_wait = cli.stay && !cli.recover && cli.prompt.is_none();
        anyhow::ensure!(
            cli.recover || cli.prompt.is_some() || (only_wait && cli.session_id.is_some()),
            "Use --supervise with -p, with --recover, or with --stay and --session"
        );
        let code = supervisor::run(supervisor::Job {
            cwd: &cwd,
            provider: provider_kind.as_str(),
            model: &model,
            effort: cli.effort.as_deref(),
            json: cli.json_output,
            result_only: cli.result_only,
            max_requests: cli.max_requests,
            timeout: cli.timeout,
            session: cli.session_id.as_deref(),
            goal: cli.gap_goal.as_deref(),
            prompt: cli.prompt.as_deref().filter(|_| !cli.recover),
            stay: cli.stay,
            only_wait,
            plugins: &cli.plugins,
            no_plugins: cli.no_plugins,
        })
        .await?;
        std::process::exit(code);
    }
    if cli.list_models {
        let client = ProviderClient::new(provider_kind, auth_store)?;
        let (mut models, mut notes) = (Vec::new(), Vec::new());
        client
            .list_models(None, |all, new_notes| {
                models = all;
                notes.extend(new_notes);
            })
            .await;
        anyhow::ensure!(!models.is_empty() || notes.is_empty(), notes.join("\n"));
        for note in notes {
            eprintln!("{note}");
        }
        for m in models {
            println!(
                "{}/{}\t{}\tctx={}k",
                m.provider.as_str(),
                m.id,
                m.name,
                m.context_window / 1000
            );
        }
        return Ok(());
    }

    let goal = cli
        .gap_goal
        .as_deref()
        .map(|spec| gap::prompt::load_goal_text(spec, &cwd))
        .transpose()?;

    let plugin_options = agent::plugins::PluginOptions {
        extra_paths: cli.plugins,
        disabled: cli.no_plugins,
    };

    if cli.acp {
        let client = Arc::new(ProviderClient::new(provider_kind, auth_store.clone())?);
        return acp::run_acp_server(
            cwd,
            auth_store,
            client,
            model,
            cli.effort,
            goal,
            plugin_options,
        )
        .await;
    }

    if cli.prompt.is_some() || cli.recover || cli.stay {
        anyhow::ensure!(
            cli.prompt.is_some() || cli.session_id.is_some() || cli.continue_session,
            "--stay needs something to wait for: use it with -p, --session or -c"
        );
        let client = ProviderClient::new(provider_kind, auth_store)?;
        let (mut runtime, _) = AgentRuntime::start(
            cwd.clone(),
            model_default::ModelSettings::load(
                provider_kind,
                &model,
                saved.as_ref(),
                cli.effort.as_deref(),
            ),
            goal,
            cli.continue_session,
            cli.session_id.as_deref(),
            startup_session,
        )?;
        runtime.max_requests_override = cli.max_requests;
        runtime.no_tools = cli.no_tools;
        let start = match cli.prompt {
            _ if cli.recover => headless::Start::Recover,
            Some(prompt) => headless::Start::Prompt(prompt),
            None => headless::Start::Wait,
        };
        let code = headless::run(
            runtime,
            &client,
            start,
            headless::RunOptions {
                json_mode: cli.json_output,
                result_only: cli.result_only,
                stay: cli.stay,
                timeout_secs: cli.timeout,
                plugins: plugin_options,
            },
        )
        .await?;
        if let Some(text) = agent::storage::prune_if_due() {
            headless::note(&text);
        }
        std::process::exit(code);
    }

    tui::run_tui(
        cwd,
        auth_store,
        (provider_kind, model, cli.effort),
        goal,
        (cli.continue_session, cli.session_id, startup_session),
        saved,
        (cli.message, notice, plugin_options),
    )
    .await?;
    if let Some(text) = agent::storage::prune_if_due() {
        headless::note(&text);
    }
    Ok(())
}

async fn run_cli_login(raw: &str, auth_store: AuthStore) -> Result<()> {
    let mut parts = raw.trim().splitn(2, char::is_whitespace);
    let target = parts.next().unwrap_or("");
    let account_name = parts.next().map(str::trim).filter(|s| !s.is_empty());
    let msg =
        provider::login_target(target, account_name, auth_store, |line| println!("{line}")).await?;
    println!("{msg}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::Parser;

    #[test]
    fn prune_rejects_conflicting_prompt_flag() {
        assert!(Cli::try_parse_from(["gap-harness", "--prune", "-p", "-"]).is_err());
        assert!(Cli::try_parse_from(["gap-harness", "--prune", "-p", "hi"]).is_err());
        assert!(Cli::try_parse_from(["gap-harness", "--prune"]).is_ok());
    }

    #[test]
    fn plugin_cli_flags_parse_and_reject_conflicts() {
        let cli = Cli::try_parse_from([
            "gap-harness",
            "--plugin",
            "/tmp/a",
            "--plugin",
            "/tmp/b/plugin.json",
        ])
        .unwrap();
        assert_eq!(cli.plugins.len(), 2);
        assert!(!cli.no_plugins);

        let safe = Cli::try_parse_from(["gap-harness", "--no-plugins"]).unwrap();
        assert!(safe.no_plugins);
        assert!(
            Cli::try_parse_from(["gap-harness", "--no-plugins", "--plugin", "/tmp/a"]).is_err()
        );
    }
}
