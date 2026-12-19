//! Per-user Server-Sent Events (SSE) broadcast hub for real-time job updates.

use super::{AppState, JobRecord, UserIdentity};
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures::stream::{self, Stream};
use serde_json::json;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct JobEventHub {
    tx: broadcast::Sender<(String, String)>,
    shutdown: CancellationToken,
}

impl Default for JobEventHub {
    fn default() -> Self {
        Self {
            tx: broadcast::channel(512).0,
            shutdown: CancellationToken::new(),
        }
    }
}

impl JobEventHub {
    pub(crate) fn close(&self) {
        self.shutdown.cancel();
    }
    pub(crate) fn emit_updated(&self, owner: &str, job: &JobRecord) {
        let _ = self.tx.send((
            owner.into(),
            json!({ "type": "updated", "job": job }).to_string(),
        ));
    }
    pub(crate) fn emit_deleted(&self, owner: &str, id: Uuid) {
        let _ = self.tx.send((
            owner.into(),
            json!({ "type": "deleted", "id": id }).to_string(),
        ));
    }
}

pub(crate) async fn job_events(
    State(st): State<AppState>,
    id: UserIdentity,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let args = (st.events.tx.subscribe(), st.events.shutdown, id.owner);
    let stream = stream::unfold(args, |(mut rx, sd, owner)| async move {
        loop {
            tokio::select! {
                biased;
                _ = sd.cancelled() => return None,
                r = rx.recv() => match r {
                    Ok((o, d)) if o == owner => {
                        return Some((Ok(Event::default().event("job").data(d)), (rx, sd, owner)));
                    }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        return Some((
                            Ok(Event::default().event("resync").data("{}")),
                            (rx, sd, owner),
                        ));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(20))
            .text("keep-alive"),
    )
}
