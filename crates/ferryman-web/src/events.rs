//! Per-user Server-Sent Events (SSE) broadcast hub for real-time job updates.

use super::{AppState, JobRecord, UserIdentity};
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures::stream::{self, Stream};
use serde_json::json;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const OWNER_CHANNEL_CAPACITY: usize = 512;

#[derive(Clone)]
enum HubMsg {
    Job(String),
    Resync,
}

#[derive(Clone, Default)]
pub(crate) struct JobEventHub {
    channels: Arc<Mutex<HashMap<String, broadcast::Sender<HubMsg>>>>,
    shutdown: CancellationToken,
}

impl JobEventHub {
    pub(crate) fn close(&self) {
        self.shutdown.cancel();
    }

    fn send(&self, owner: &str, msg: HubMsg) {
        let mut channels = self.channels.lock().expect("event hub lock");
        let remove = if let Some(tx) = channels.get(owner) {
            tx.receiver_count() == 0 || tx.send(msg).is_err()
        } else {
            false
        };
        if remove {
            channels.remove(owner);
        }
    }

    fn subscribe(&self, owner: &str) -> broadcast::Receiver<HubMsg> {
        let mut channels = self.channels.lock().expect("event hub lock");
        if channels.len() >= 128 {
            channels.retain(|_, tx| tx.receiver_count() > 0);
        }
        channels
            .entry(owner.to_string())
            .or_insert_with(|| broadcast::channel(OWNER_CHANNEL_CAPACITY).0)
            .subscribe()
    }

    pub(crate) fn emit_updated(&self, owner: &str, job: &JobRecord) {
        self.send(
            owner,
            HubMsg::Job(json!({ "type": "updated", "job": job }).to_string()),
        );
    }

    pub(crate) fn emit_deleted(&self, owner: &str, id: Uuid) {
        self.send(
            owner,
            HubMsg::Job(json!({ "type": "deleted", "id": id }).to_string()),
        );
    }

    pub(crate) fn emit_resync(&self, owner: &str) {
        self.send(owner, HubMsg::Resync);
    }
}

pub(crate) async fn job_events(
    State(st): State<AppState>,
    id: UserIdentity,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let hub = st.jobs.events();
    let rx = hub.subscribe(&id.owner);
    let args = (rx, hub.shutdown.clone());
    let stream = stream::unfold(args, |(mut rx, sd)| async move {
        tokio::select! {
            biased;
            _ = sd.cancelled() => None,
            r = rx.recv() => match r {
                Ok(HubMsg::Job(d)) => {
                    Some((Ok(Event::default().event("job").data(d)), (rx, sd)))
                }
                Ok(HubMsg::Resync) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    Some((
                        Ok(Event::default().event("resync").data("{}")),
                        (rx, sd),
                    ))
                }
                Err(broadcast::error::RecvError::Closed) => None,
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(20))
            .text("keep-alive"),
    )
}
