//! Mirror ordered root session IDs through the same space as the phone and TUI.
//! The server sequences commits; a window keeps its own selection, drafts and tab metadata.
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use opencode_kernel::Slot;
use opencode_kit::client::Server;
use opencode_kit::servers::ServerKey;
use rune::{Tracked, Tx};
use serde_json::{Value, json};

use crate::App;
use crate::servers::runtime;
use crate::tabs::Tab;

const SPACE: &str = "opencode.session-tabs.v1";
const KEY: &str = "open";
type Layout = Vec<String>;

pub(crate) static SYNC: Slot<Sync> = Slot::new();

#[derive(Default)]
pub(crate) struct Sync {
    versions: (u64, u64),
    peers: HashMap<ServerKey, Peer>,
}

struct Peer {
    stream: String,
    base: Layout,
    phase: Phase,
}

struct Update {
    revision: u64,
    // An invalid value still occupies the key. Ignore it and stay subscribed for a repair.
    ids: Option<Layout>,
}

enum Phase {
    Offline { sent: Option<Layout> },
    Reading { sent: Option<Layout>, latest: Option<Update> },
    Ready { revision: u64 },
    Writing { sent: Layout, latest: Option<Update> },
}

enum Event {
    Read { revision: u64, snapshot: Option<Update> },
    Changed(Update),
    Local,
    Written(u64),
    Rejected,
    Retry,
}

enum Action {
    Apply(Layout),
    Write { ids: Layout, revision: u64 },
    Read(Duration),
}

impl Peer {
    fn take_sent(&mut self) -> Option<Layout> {
        match &mut self.phase {
            Phase::Writing { sent, .. } => Some(std::mem::take(sent)),
            Phase::Offline { sent } | Phase::Reading { sent, .. } => sent.take(),
            Phase::Ready { .. } => None,
        }
    }

    // Keep the last acknowledged layout as the base until a write succeeds. A read after
    // a disconnect or failed request can then replay just the edits made in this window.
    fn step(&mut self, event: Event, local: &Layout) -> Option<Action> {
        let remote = match event {
            Event::Read { revision, snapshot } => {
                let Phase::Reading { latest, .. } = &mut self.phase else { return None };
                let update = latest.take().into_iter().chain(snapshot).max_by_key(|u| u.revision);
                let Some(update) = update else {
                    self.phase = Phase::Ready { revision };
                    if !local.is_empty() { return Some(self.write(local.clone(), revision)); }
                    self.base.clear();
                    return None;
                };
                update
            }
            Event::Changed(update) => match &mut self.phase {
                Phase::Reading { latest, .. } | Phase::Writing { latest, .. } => {
                    if latest.as_ref().is_none_or(|u| u.revision < update.revision) {
                        *latest = Some(update);
                    }
                    return None;
                }
                Phase::Ready { revision } if update.revision > *revision => update,
                _ => return None,
            },
            Event::Local => {
                let Phase::Ready { revision } = self.phase else { return None };
                return (*local != self.base).then(|| self.write(local.clone(), revision));
            }
            Event::Written(revision) => {
                let Phase::Writing { sent, latest } = &mut self.phase else { return None };
                self.base = std::mem::take(sent);
                let later = latest.take().filter(|change| change.revision > revision);
                self.phase = Phase::Ready { revision };
                let Some(update) = later else { return self.step(Event::Local, local) };
                update
            }
            Event::Rejected => {
                // A rejected write never committed. Use the winning update if it already arrived.
                let Phase::Writing { latest, .. } = &mut self.phase else { return None };
                let update = latest.take();
                self.phase = Phase::Reading { sent: None, latest: None };
                let Some(update) = update else { return Some(Action::Read(Duration::from_secs(2))) };
                update
            }
            Event::Retry => {
                self.phase = Phase::Reading { sent: self.take_sent(), latest: None };
                return Some(Action::Read(Duration::from_secs(2)));
            }
        };
        let sent = self.take_sent();
        self.phase = Phase::Ready { revision: remote.revision };
        let Some(ids) = remote.ids else { return self.step(Event::Local, local) };
        let before = std::mem::replace(&mut self.base, ids);
        if *local != before || sent.is_some() {
            // A lost acknowledgement can hide a committed edit that was then undone locally.
            let merged = match sent {
                Some(sent) if sent != *local => merge(&merge(&self.base, &before, &sent), &sent, local),
                _ => merge(&self.base, &before, local),
            };
            if merged != self.base { return Some(self.write(merged, remote.revision)); }
        }
        (*local != self.base).then(|| Action::Apply(self.base.clone()))
    }

    fn write(&mut self, ids: Layout, revision: u64) -> Action {
        self.phase = Phase::Writing { sent: ids.clone(), latest: None };
        Action::Write { ids, revision }
    }
}

fn merge(remote: &Layout, before: &Layout, after: &Layout) -> Layout {
    if remote == before { return after.clone(); }
    let old: HashSet<_> = before.iter().collect();
    let kept: HashSet<_> = after.iter().collect();
    let known: HashSet<_> = remote.iter().collect();
    let appended = before.iter().filter(|id| kept.contains(id)).chain(after.iter().filter(|id| !old.contains(id)));
    if appended.ne(after) {
        // Local move or insertion: keep that order, excluding remotely closed tabs.
        return after.iter().filter(|id| !old.contains(id) || known.contains(id))
            .chain(remote.iter().filter(|id| !old.contains(id) && !kept.contains(id))).cloned().collect();
    }
    let mut ids: Layout = remote.iter().filter(|id| !old.contains(id) || kept.contains(id)).cloned().collect();
    ids.extend(after.iter().filter(|id| !old.contains(id) && !known.contains(id)).cloned());
    ids
}

fn shared(s: &App, key: &ServerKey, tab: &Tab) -> bool {
    !tab.is_draft() && tab.server == *key && !Tracked::untracked(&s.queue.starts).has_for(key, &tab.id)
}

fn layout(s: &App, key: &ServerKey) -> Layout {
    Tracked::untracked(&s.tabs).iter().filter(|tab| shared(s, key, tab)).map(|tab| tab.id.clone()).collect()
}

fn decode(value: &Value) -> Option<Layout> {
    let mut ids: Layout = serde_json::from_str(value.as_str()?).ok()?;
    let mut seen = HashSet::new();
    if !ids.iter().all(|id| id.starts_with("ses_") && id.len() > 4
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')) {
        return None;
    }
    ids.retain(|id| seen.insert(id.clone()));
    Some(ids)
}

async fn read(server: &Server, stream: &str) -> Option<Event> {
    let body = json!({"spaces": [{"space": SPACE}]});
    let response = server.write("POST", "/api/experimental/space/sync", Some(body)).await.ok()?;
    let page = &response["pages"][0];
    let revision = page["revision"].as_u64()?;
    let snapshot = page["entries"].as_array()?.iter().find(|entry| entry["key"] == KEY)
        .map(|entry| Update { revision, ids: decode(&entry["value"]) });
    let body = json!({"stream": stream, "spaces": [{"space": SPACE, "cursor": page["cursor"].as_str()?}]});
    server.write("POST", "/api/experimental/space/subscribe", Some(body)).await.ok()?;
    Some(Event::Read { revision, snapshot })
}

fn request(s: &App, stream: String, action: Action) {
    let delay = match action { Action::Read(delay) => delay, _ => Duration::ZERO };
    s.job_after_async(delay, move |server| async move {
        let reply = match action {
            Action::Read(_) => read(&server, &stream).await,
            Action::Write { ids, revision } => {
                let value = serde_json::to_string(&ids).expect("session IDs serialize");
                let body = json!({"changes": [{"space": SPACE, "key": KEY, "value": value, "ifRevision": revision}]});
                match server.write("POST", "/api/experimental/space/write", Some(body)).await {
                    Ok(response) => response["spaces"][0]["revision"].as_u64().map(Event::Written),
                    Err(error) if error.status() == Some(400) => Some(Event::Rejected),
                    Err(_) => None,
                }
            }
            Action::Apply(_) => unreachable!(),
        };
        Box::new(move |s: &mut App, tx: &mut Tx| {
            let key = runtime::active(s).clone();
            if s.kernel.slots.untracked(&SYNC).peers.get(&key).is_some_and(|p| p.stream == stream && !matches!(p.phase, Phase::Offline { .. })) {
                dispatch(s, &key, reply.unwrap_or(Event::Retry), tx);
            }
        }) as crate::jobs::Apply
    });
}

pub(crate) fn event(s: &mut App, ty: &str, data: &Value, tx: &mut Tx) {
    let key = runtime::active(s).clone();
    if ty == "server.connected" {
        if !s.can_write() || s.window.is_settings() || s.session_list_surface() { return; }
        let Some(stream) = data["stream"].as_str() else { return };
        let mut peer = s.kernel.slots.get_mut(&SYNC).peers.remove(&key);
        let sent = peer.as_mut().and_then(Peer::take_sent);
        let base = peer.map_or_else(|| layout(s, &key), |peer| peer.base);
        s.kernel.slots.get_mut(&SYNC).peers.insert(key, Peer {
            stream: stream.to_owned(), base, phase: Phase::Reading { sent, latest: None },
        });
        request(s, stream.to_owned(), Action::Read(Duration::ZERO));
    } else if data["space"] == SPACE {
        match ty {
            "experimental.space.updated" if data["key"] == KEY => {
                if let Some(revision) = data["revision"].as_u64() {
                    dispatch(s, &key, Event::Changed(Update { revision, ids: decode(&data["value"]) }), tx);
                }
            }
            "experimental.space.resync" => dispatch(s, &key, Event::Retry, tx),
            _ => {}
        }
    }
}

pub(crate) fn disconnect(s: &mut App, key: &ServerKey) {
    if let Some(peer) = s.kernel.slots.get_mut(&SYNC).peers.get_mut(key) {
        peer.phase = Phase::Offline { sent: peer.take_sent() };
    }
}

pub(crate) fn poll(s: &mut App, _: f64, tx: &mut Tx) -> bool {
    let versions = (Tracked::version(&s.tabs), Tracked::version(&s.queue.starts));
    let sync = s.kernel.slots.untracked(&SYNC);
    if sync.versions == versions || sync.peers.is_empty() { return false; }
    let keys: Vec<_> = sync.peers.keys().cloned().collect();
    s.kernel.slots.get_mut(&SYNC).versions = versions;
    for key in keys {
        if runtime::with_server(s, &key, |s| dispatch(s, &key, Event::Local, tx)).is_none() {
            s.kernel.slots.get_mut(&SYNC).peers.remove(&key);
        }
    }
    false
}

fn dispatch(s: &mut App, key: &ServerKey, event: Event, tx: &mut Tx) {
    let local = layout(s, key);
    let Some(peer) = s.kernel.slots.get_mut(&SYNC).peers.get_mut(key) else { return };
    let Some(action) = peer.step(event, &local) else { return };
    if let Action::Apply(ids) = action {
        apply(s, key, ids, tx);
        return;
    }
    let stream = peer.stream.clone();
    // Applying the layout can select a neighbour on a different server.
    let merged = match &action {
        Action::Write { ids, .. } if *ids != local => Some(ids.clone()),
        _ => None,
    };
    request(s, stream, action);
    if let Some(ids) = merged { apply(s, key, ids, tx); }
}

fn apply(s: &mut App, key: &ServerKey, ids: Layout, tx: &mut Tx) {
    let mut existing: HashMap<_, _> = s.tabs.iter()
        .filter(|tab| shared(s, key, tab))
        .map(|tab| (tab.id.clone(), tab.clone())).collect();
    let starts = Tracked::untracked(&s.queue.starts);
    let mut ordered = ids.into_iter().filter(|id| !starts.has_for(key, id)).map(|id| {
        existing.remove(&id).unwrap_or_else(|| {
            s.fetch_missing_lineage(&id);
            s.background_tab(id)
        })
    }).collect::<Vec<_>>().into_iter();
    // Leave drafts, unconfirmed starts and other servers in place. Keep tabs being
    // removed until their new neighbours exist so normal close handling can select one.
    for tab in s.tabs.iter_mut() {
        if tab.is_draft() || tab.server != *key || starts.has_for(key, &tab.id) || existing.contains_key(&tab.id) {
            continue;
        }
        if let Some(next) = ordered.next() { *tab = next; }
    }
    s.tabs.extend(ordered);
    if existing.is_empty() {
        s.save_tabs();
    } else {
        s.close_tabs_bulk(&existing.values().map(Tab::uid).collect::<Vec<_>>(), tx);
    }
}
