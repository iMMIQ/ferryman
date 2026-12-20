//! ferryman — translate documents into bilingual or translated-only output via an OpenAI-compatible API.

use anyhow::{Result, bail, ensure};
use clap::Parser;
use ferryman::batch::{BatchOpts, BatchProgress, collect_inputs, run_batch_controlled};
use ferryman::cache::Cache;
use ferryman::engine::{Engine, build_translation_client};
use ferryman::format::{Format, OutputMode};
use ferryman::model_api::{
    DEFAULT_BATCH_SIZE, DEFAULT_CONTEXT_SEGMENTS, DEFAULT_REQUEST_TIMEOUT_SECONDS, ModelTarget,
    PromptAdapter,
};
use indicatif::{ProgressBar, ProgressStyle};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(
    name = "ferryman",
    about = "Translate documents into bilingual or translated-only output via an OpenAI-compatible API (EPUB, DOCX, PDF, SRT, VTT, ASS, LRC, TXT, MD)"
)]
struct Cli {
    #[arg(long, short = 'i')]
    input: PathBuf,
    #[arg(long, short = 'o', conflicts_with = "in_place")]
    output: Option<PathBuf>,
    #[arg(long)]
    in_place: bool,
    #[arg(long, value_enum, default_value_t = OutputMode::Bilingual)]
    mode: OutputMode,
    #[arg(long, default_value = "http://127.0.0.1:8088/v1")]
    endpoint: String,
    #[arg(long, default_value = "index-translate-2b")]
    model: String,
    #[arg(long, value_enum, default_value_t = PromptAdapter::Generic)]
    adapter: PromptAdapter,
    #[arg(long)]
    api_key: Option<String>,
    #[arg(long, default_value = "中文")]
    target: String,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long, default_value_t = DEFAULT_BATCH_SIZE)]
    subtitle_batch_size: usize,
    #[arg(long, default_value_t = DEFAULT_CONTEXT_SEGMENTS)]
    subtitle_context: usize,
    #[arg(long)]
    no_cache: bool,
    #[arg(long, conflicts_with = "no_cache")]
    cache_dir: Option<PathBuf>,
    #[arg(long, default_value_t = DEFAULT_REQUEST_TIMEOUT_SECONDS)]
    timeout: u64,
    #[arg(long, default_value_t = 8192)]
    context_length: u32,
    #[arg(long, default_value_t = 4096)]
    max_output_tokens: u32,
    #[arg(long, default_value_t = 32)]
    concurrency: usize,
}

fn default_cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })
        .map(|base| base.join("ferryman"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .without_time()
        .init();
    let cli = Cli::parse();
    let target_lang = cli.target.trim().to_string();
    ensure!(!target_lang.is_empty(), "--target must not be empty");
    ensure!(cli.timeout > 0, "--timeout must be greater than 0");
    ensure!(cli.limit != Some(0), "--limit must be greater than 0");
    ensure!(
        cli.subtitle_batch_size > 0,
        "--subtitle-batch-size must be greater than 0"
    );
    if cli.input.is_dir() && cli.output.is_some() {
        bail!("--output cannot be combined with a directory input; use --in-place or drop both");
    }
    if let Some(ref out) = cli.output {
        let raw = out.as_os_str().to_string_lossy();
        ensure!(
            !raw.is_empty() && !raw.ends_with(std::path::MAIN_SEPARATOR) && !raw.ends_with('/'),
            "--output must specify a file path, not an empty or directory path: {}",
            out.display()
        );
        ensure!(
            !out.is_dir(),
            "--output points to an existing directory: {}",
            out.display()
        );
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure!(
                parent.is_dir(),
                "--output parent directory does not exist: {}",
                parent.display()
            );
        }
    }
    let inputs = if cli.input.is_dir() {
        let files = collect_inputs(&cli.input)?;
        eprintln!(
            "input dir {}: {} supported file(s) (recursed)",
            cli.input.display(),
            files.len()
        );
        files
    } else if !cli.input.exists() && cli.input.extension().is_none() {
        anyhow::bail!("input path does not exist: {}", cli.input.display());
    } else {
        Format::from_path(&cli.input)?;
        vec![cli.input.clone()]
    };

    let mut target = ModelTarget::from_endpoint(&cli.endpoint, &cli.model, cli.concurrency);
    target.adapter = cli.adapter;
    target.context_length = cli.context_length;
    target.max_output_tokens = cli.max_output_tokens;
    target.validate()?;

    let api_key = cli
        .api_key
        .or_else(|| std::env::var("FERRYMAN_API_KEY").ok())
        .filter(|k| !k.is_empty());
    let client = build_translation_client(Duration::from_secs(cli.timeout), api_key.as_deref())?;
    let cache =
        if cli.no_cache {
            None
        } else if let Some(dir) = cli.cache_dir {
            Some(Cache::open(Some(dir.clone())).ok_or_else(|| {
                anyhow::anyhow!("failed to open cache directory: {}", dir.display())
            })?)
        } else {
            Cache::open(default_cache_dir())
        };
    let prompt_char_budget = target.prompt_char_budget();
    let engine = Engine::new(client, target, target_lang, cache);

    let pb = ProgressBar::new(0);
    pb.set_style(
        ProgressStyle::with_template("  [{bar:20.cyan/blue}] {pos}/{len} ({elapsed}) {msg}")
            .unwrap()
            .progress_chars("=>-"),
    );
    pb.set_message("translating");

    let cancel = CancellationToken::new();
    let sig = cancel.clone();
    let sig_task = tokio::spawn(async move {
        #[cfg(unix)]
        let term = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        #[cfg(not(unix))]
        let term = std::future::pending::<()>();
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                if res.is_ok() {
                    sig.cancel();
                }
            }
            () = term => {
                sig.cancel();
            }
        }
    });
    let bar = pb.clone();
    let summary = run_batch_controlled(
        &engine,
        inputs,
        BatchOpts {
            mode: cli.mode,
            in_place: cli.in_place,
            output: cli.output,
            batch_size: cli.subtitle_batch_size,
            context: cli.subtitle_context,
            limit: cli.limit,
            prompt_char_budget,
        },
        cancel,
        Arc::new(move |p: BatchProgress| {
            bar.set_length(p.total as u64);
            bar.set_position(p.completed as u64);
        }),
    )
    .await;
    sig_task.abort();
    pb.finish_and_clear();

    eprintln!(
        "\nbatch: {} file(s) ok, {} failed; {} segment(s) translated, {} failed{}",
        summary.ok_files,
        summary.failed_files.len(),
        summary.translated,
        summary.failed,
        if summary.cancelled {
            " (interrupted)"
        } else {
            ""
        }
    );
    for (p, m) in &summary.failed_files {
        eprintln!("  failed: {} ({m})", p.display());
    }
    ensure!(!summary.cancelled, "translation interrupted");
    ensure!(
        summary.failed_files.is_empty() && summary.failed == 0,
        "translation incomplete: {} files and {} segments failed",
        summary.failed_files.len(),
        summary.failed
    );
    Ok(())
}
