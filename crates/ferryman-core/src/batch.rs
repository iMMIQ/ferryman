//! Bounded-memory, shared-concurrency batch translation pipeline.

use crate::engine::{Engine, Unit, UnitDone};
use crate::format::{Document, Format, OutputMode, Segment, Strategy};
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

pub const BILINGUAL_OUTPUT_SUFFIX: &str = "bilingual";
pub const TRANSLATED_OUTPUT_SUFFIX: &str = "translated";

#[derive(Clone)]
pub struct BatchOpts {
    pub mode: OutputMode,
    pub in_place: bool,
    pub output: Option<PathBuf>,
    pub batch_size: usize,
    pub context: usize,
    pub limit: Option<usize>,
    pub prompt_char_budget: usize,
}

#[derive(Default)]
pub struct BatchSummary {
    pub ok_files: usize,
    pub failed_files: Vec<(PathBuf, String)>,
    pub translated: usize,
    pub failed: usize,
    pub cancelled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct BatchProgress {
    pub total: usize,
    pub completed: usize,
    pub translated: usize,
    pub failed: usize,
}

pub type ProgressCallback = Arc<dyn Fn(BatchProgress) + Send + Sync>;

fn parser_limiter() -> Arc<Semaphore> {
    static LIMITER: OnceLock<Arc<Semaphore>> = OnceLock::new();
    LIMITER.get_or_init(|| Arc::new(Semaphore::new(2))).clone()
}

async fn parse_file(
    input: PathBuf,
    opts: BatchOpts,
    mut budget: Option<usize>,
) -> Result<(Box<dyn Document + Send>, Vec<Unit>, Option<usize>)> {
    let permit = parser_limiter().acquire_owned().await.unwrap();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let format = Format::from_path(&input)?;
        let doc = crate::format::open(&input, Some(format))?;
        let segments = doc.segments();
        tracing::info!(input = %input.display(), blocks = segments.len(), format = doc.format_name(), "parsed input document");
        let strategy = match doc.strategy() {
            Strategy::Independent => Strategy::Independent,
            Strategy::Batched { .. } => Strategy::Batched { batch_size: opts.batch_size, context: opts.context },
        };
        let units = build_units(&segments, strategy, &mut budget, opts.prompt_char_budget);
        Ok((doc, units, budget))
    })
    .await
    .context("parse task failed")?
}

struct BatchCtx {
    unit_sem: Semaphore,
    parse_gate: AsyncMutex<()>,
    budget: Mutex<Option<usize>>,
    state: Mutex<(BatchSummary, BatchProgress)>,
    cancel: CancellationToken,
    opts: BatchOpts,
    on_progress: ProgressCallback,
    concurrency: usize,
}

async fn run_one_unit(engine: &Engine, sem: &Semaphore, unit: Unit) -> Option<UnitDone> {
    let _p = sem.acquire().await.ok()?;
    Some(engine.exec_unit(unit).await)
}

async fn run_one_file(engine: &Engine, ctx: &BatchCtx, input: PathBuf) {
    let (mut doc, units) = {
        let Some(_gate) = ctx.cancel.run_until_cancelled(ctx.parse_gate.lock()).await else {
            ctx.state.lock().unwrap().0.cancelled = true;
            return;
        };
        let cur = *ctx.budget.lock().unwrap();
        if cur == Some(0) {
            return;
        }
        let Some(res) = ctx
            .cancel
            .run_until_cancelled(parse_file(input.clone(), ctx.opts.clone(), cur))
            .await
        else {
            ctx.state.lock().unwrap().0.cancelled = true;
            return;
        };
        match res {
            Ok((doc, units, next)) => {
                *ctx.budget.lock().unwrap() = next;
                (doc, units)
            }
            Err(e) => {
                ctx.state
                    .lock()
                    .unwrap()
                    .0
                    .failed_files
                    .push((input, format!("{e:#}")));
                return;
            }
        }
    };
    let attempted: usize = units.iter().map(Unit::attempted).sum();
    {
        let mut st = ctx.state.lock().unwrap();
        st.1.total += attempted;
        (ctx.on_progress)(st.1.clone());
    }

    let mut in_flight = stream::iter(units)
        .map(|unit| run_one_unit(engine, &ctx.unit_sem, unit))
        .buffer_unordered(ctx.concurrency);
    let mut pairs = Vec::new();
    let mut cancelled = false;
    loop {
        match ctx.cancel.run_until_cancelled(in_flight.next()).await {
            Some(Some(Some(done))) => {
                let mut st = ctx.state.lock().unwrap();
                let ok = done.pairs.len();
                st.0.translated += ok;
                st.0.failed += done.attempted - ok;
                st.1.completed += done.attempted;
                st.1.translated = st.0.translated;
                st.1.failed = st.0.failed;
                (ctx.on_progress)(st.1.clone());
                pairs.extend(done.pairs);
            }
            Some(Some(None)) => {}
            Some(None) => break,
            None => {
                ctx.state.lock().unwrap().0.cancelled = true;
                cancelled = true;
                break;
            }
        }
    }
    if cancelled || ctx.cancel.is_cancelled() {
        ctx.state.lock().unwrap().0.cancelled = true;
        return;
    }
    if attempted > 0 && pairs.is_empty() {
        ctx.state
            .lock()
            .unwrap()
            .0
            .failed_files
            .push((input, "all translation requests failed".into()));
        return;
    }

    pairs.sort_by_key(|(id, _)| *id);
    let out_path = if ctx.opts.in_place {
        input.clone()
    } else {
        ctx.opts
            .output
            .clone()
            .unwrap_or_else(|| suffixed_output_path(&input, ctx.opts.mode))
    };
    let mode = ctx.opts.mode;
    let write_cancel = ctx.cancel.clone();
    let write_res = tokio::task::spawn_blocking(move || -> Result<bool> {
        let parent = out_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut builder = tempfile::Builder::new();
        builder.prefix(".ferryman-tmp-");
        #[cfg(unix)]
        let existing_perms = {
            use std::os::unix::fs::PermissionsExt;
            let existing = std::fs::metadata(&out_path).ok().map(|m| m.permissions());
            if existing.is_none() {
                builder.permissions(std::fs::Permissions::from_mode(0o666));
            }
            existing
        };
        let tmp = builder
            .tempfile_in(parent)
            .with_context(|| format!("create temporary output in {}", parent.display()))?;
        let (file, tmp_path) = tmp.into_parts();
        drop(file);
        doc.write(&pairs, tmp_path.as_ref(), mode)
            .with_context(|| format!("write {}", out_path.display()))?;
        #[cfg(unix)]
        if let Some(perms) = existing_perms {
            std::fs::set_permissions(&tmp_path, perms)
                .with_context(|| format!("restore permissions on {}", out_path.display()))?;
        }
        if write_cancel.is_cancelled() {
            return Ok(false);
        }
        tmp_path
            .persist(&out_path)
            .with_context(|| format!("rename into place {}", out_path.display()))?;
        Ok(true)
    })
    .await;
    let mut st = ctx.state.lock().unwrap();
    match write_res {
        Ok(Ok(true)) => st.0.ok_files += 1,
        Ok(Ok(false)) => st.0.cancelled = true,
        Ok(Err(e)) => st.0.failed_files.push((input, format!("{e:#}"))),
        Err(e) => {
            st.0.failed_files
                .push((input, format!("write task failed: {e}")))
        }
    }
}

pub async fn run_batch_controlled(
    engine: &Engine,
    inputs: Vec<PathBuf>,
    opts: BatchOpts,
    cancel: CancellationToken,
    on_progress: ProgressCallback,
) -> BatchSummary {
    if inputs.len() > 1 && opts.output.is_some() {
        let mut summary = BatchSummary::default();
        for input in inputs {
            summary.failed_files.push((
                input,
                "--output cannot be combined with multiple input files".into(),
            ));
        }
        return summary;
    }
    let concurrency = engine.concurrency().max(1);
    let ctx = BatchCtx {
        unit_sem: Semaphore::new(concurrency),
        parse_gate: AsyncMutex::new(()),
        budget: Mutex::new(opts.limit),
        state: Mutex::new((BatchSummary::default(), BatchProgress::default())),
        cancel,
        opts,
        on_progress,
        concurrency,
    };

    // Cap simultaneously open parsed documents in RAM while inner unit concurrency
    // still saturates the model endpoint at full `concurrency`.
    let file_concurrency = concurrency.min(4);
    stream::iter(inputs)
        .map(|input| run_one_file(engine, &ctx, input))
        .buffer_unordered(file_concurrency)
        .for_each(|()| async {})
        .await;

    let (summary, progress) = ctx.state.into_inner().unwrap();
    (ctx.on_progress)(progress);
    summary
}

fn build_units(
    segments: &[Segment],
    strategy: Strategy,
    budget: &mut Option<usize>,
    prompt_char_budget: usize,
) -> Vec<Unit> {
    let take = |b: &mut Option<usize>, want: usize| match b {
        Some(rem) => {
            let c = want.min(*rem);
            *rem -= c;
            c
        }
        None => want,
    };
    let mut units = Vec::new();
    match strategy {
        Strategy::Independent => {
            for seg in segments {
                if take(budget, 1) == 0 {
                    break;
                }
                units.push(Unit::Single {
                    id: seg.id,
                    text: seg.text.clone(),
                });
            }
        }
        Strategy::Batched {
            batch_size,
            context,
        } => {
            let (batch_size, mut i) = (batch_size.max(1), 0);
            while i < segments.len() {
                let n = budget.map_or(batch_size.min(segments.len() - i), |r| {
                    batch_size.min(segments.len() - i).min(r)
                });
                if n == 0 {
                    break;
                }
                let min_ctx = i.saturating_sub(context);
                let (ctx_start, ctx_chars) = if prompt_char_budget > 0 {
                    let max_ctx_chars = prompt_char_budget / 2;
                    let mut start = i;
                    let mut used = 0usize;
                    while start > min_ctx {
                        let next_len = segments[start - 1].text.len() + 1;
                        if used + next_len > max_ctx_chars {
                            break;
                        }
                        used += next_len;
                        start -= 1;
                    }
                    (start, used)
                } else {
                    (min_ctx, 0)
                };
                let end = if prompt_char_budget > 0 {
                    let mut chars = ctx_chars;
                    let mut sub = i;
                    while sub < i + n {
                        chars += segments[sub].text.len() + 16;
                        if sub > i && chars > prompt_char_budget {
                            break;
                        }
                        sub += 1;
                    }
                    sub
                } else {
                    i + n
                };
                take(budget, end - i);
                units.push(Unit::Batch {
                    ids: segments[i..end].iter().map(|s| s.id).collect(),
                    cues: segments[i..end].iter().map(|s| s.text.clone()).collect(),
                    context: segments[ctx_start..i]
                        .iter()
                        .map(|s| s.text.clone())
                        .collect(),
                });
                i = end;
            }
        }
    }
    units
}

pub fn collect_inputs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(true)
    {
        let entry = entry.with_context(|| format!("walk {}", root.display()))?;
        if entry.file_type().is_file()
            && Format::from_path(entry.path()).is_ok()
            && !is_generated_output(entry.path())
        {
            out.push(entry.into_path());
        }
    }
    out.sort();
    Ok(out)
}

pub fn is_generated_output(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit_once('.'))
        .is_some_and(|(_, last)| matches!(last, BILINGUAL_OUTPUT_SUFFIX | TRANSLATED_OUTPUT_SUFFIX))
}

pub fn suffixed_output_path(path: &Path, mode: OutputMode) -> PathBuf {
    let suffix = match mode {
        OutputMode::Bilingual => BILINGUAL_OUTPUT_SUFFIX,
        OutputMode::Replace => TRANSLATED_OUTPUT_SUFFIX,
    };
    let mut name = path
        .file_stem()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".");
    name.push(suffix);
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segs(texts: &[&str]) -> Vec<Segment> {
        texts
            .iter()
            .enumerate()
            .map(|(id, t)| Segment {
                id,
                text: (*t).into(),
            })
            .collect()
    }

    #[test]
    fn unit_building_respects_budget_context_and_prompt_char_cap() {
        let s = segs(&[
            "a".repeat(200).as_str(),
            "b".repeat(200).as_str(),
            "c".repeat(200).as_str(),
        ]);
        let mut budget = Some(2);
        let units = build_units(
            &s,
            Strategy::Batched {
                batch_size: 10,
                context: 1,
            },
            &mut budget,
            350,
        );
        assert_eq!(units.len(), 2);
        assert_eq!(budget, Some(0));
        // Oversized context (200 chars > 350 / 2) is trimmed instead of blowing the budget.
        match &units[1] {
            Unit::Batch { context, .. } => assert!(context.is_empty()),
            Unit::Single { .. } => panic!("expected batch unit"),
        }

        // Default discovered 2048/768 model (prompt_char_budget = 384) must still batch short cues.
        let short = segs(&["Hello", "World", "How are you?", "Fine thanks."]);
        let batched = build_units(
            &short,
            Strategy::Batched {
                batch_size: 25,
                context: 3,
            },
            &mut None,
            384,
        );
        assert_eq!(batched.len(), 1);
        assert_eq!(
            build_units(&segs(&["x", "y"]), Strategy::Independent, &mut None, 0).len(),
            2
        );
    }

    #[test]
    fn output_paths_and_generated_detection() {
        let p = Path::new("/tmp/book.epub");
        let (bi, tr) = (
            suffixed_output_path(p, OutputMode::Bilingual),
            suffixed_output_path(p, OutputMode::Replace),
        );
        assert_eq!(
            (bi.as_path(), tr.as_path()),
            (
                Path::new("/tmp/book.bilingual.epub"),
                Path::new("/tmp/book.translated.epub")
            )
        );
        assert!(is_generated_output(&bi) && is_generated_output(&tr) && !is_generated_output(p));
    }

    #[tokio::test]
    async fn cancelled_batch_does_not_write_or_overwrite_in_place() {
        use axum::{Router, routing::post};
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                ""
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        crate::engine::ensure_tls_provider();
        let target = crate::model_api::ModelTarget::from_endpoint(&url, "m", 1);
        let engine = Engine::new(reqwest::Client::new(), target, "zh".into(), None);

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("doc.txt");
        std::fs::write(&src, "Original line 1\nOriginal line 2\n").unwrap();
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            c.cancel();
        });
        let summary = run_batch_controlled(
            &engine,
            vec![src.clone()],
            BatchOpts {
                mode: OutputMode::Replace,
                in_place: true,
                output: None,
                batch_size: 1,
                context: 0,
                limit: None,
                prompt_char_budget: 0,
            },
            cancel,
            Arc::new(|_| {}),
        )
        .await;
        assert!(summary.cancelled);
        assert_eq!(summary.ok_files, 0);
        assert_eq!(
            std::fs::read_to_string(&src).unwrap(),
            "Original line 1\nOriginal line 2\n"
        );
        assert!(!dir.path().join("doc.txt.ferryman-tmp").exists());
        srv.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_write_succeeds_for_readonly_target_and_preserves_mode() {
        use axum::{Router, routing::post};
        use std::os::unix::fs::PermissionsExt;

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                r#"{"choices":[{"message":{"content":"<c1>译文</c1>"},"finish_reason":"stop"}]}"#
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        crate::engine::ensure_tls_provider();
        let target = crate::model_api::ModelTarget::from_endpoint(&url, "m", 1);
        let engine = Engine::new(reqwest::Client::new(), target, "zh".into(), None);

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("ro.txt");
        std::fs::write(&src, "Hello\n").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o444)).unwrap();

        let summary = run_batch_controlled(
            &engine,
            vec![src.clone()],
            BatchOpts {
                mode: OutputMode::Replace,
                in_place: true,
                output: None,
                batch_size: 1,
                context: 0,
                limit: None,
                prompt_char_budget: 0,
            },
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await;
        assert_eq!(summary.ok_files, 1, "failed={:?}", summary.failed_files);
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "译文\n");
        assert_eq!(
            std::fs::metadata(&src).unwrap().permissions().mode() & 0o777,
            0o444
        );
        srv.abort();
    }
}
