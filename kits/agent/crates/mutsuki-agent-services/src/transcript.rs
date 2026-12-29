//! Legacy transcript compatibility owned by the Runtime domain.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mutsuki_agent_contracts::{
    AgentError, AgentEvent, AgentEventEnvelope, AgentMessage, AgentResult, AgentRole, AgentSession,
    AgentSessionAppendRequest, AgentSessionCreateRequest, AgentSessionForkRequest,
    AgentSessionGetRequest, AgentSessionSnapshotRequest,
};
use mutsuki_agent_sdk::{session_cell_ref, session_resource_ref};

const SESSION_OWNER_ID: &str = "mutsuki.agent.runtime.session";
type SessionEventSubscribers = BTreeMap<String, BTreeMap<u64, Sender<Vec<AgentEventEnvelope>>>>;

pub trait SessionPersistence: Send + Sync {
    fn load(&self) -> AgentResult<Vec<AgentSession>>;
    fn store(&self, session: &AgentSession) -> AgentResult<()>;
}

/// Persistence that can read one session, so that the store only holds those used last. The store is
/// locked during every call, so none of them may call back into it.
pub trait OnDemandSessionPersistence: SessionPersistence {
    /// The ids of all stored sessions, also of those that cannot be read.
    fn session_ids(&self) -> AgentResult<Vec<String>>;
    /// `None` if it is not stored. Fails if it cannot be read, which says nothing about the others.
    fn load_session(&self, session_id: &str) -> AgentResult<Option<AgentSession>>;
}

/// The sessions in memory. All of them if `on_demand` is `None`; otherwise those used last.
#[derive(Default)]
struct LoadedSessions {
    sessions: BTreeMap<String, AgentSession>,
    on_demand: Option<OnDemand>,
}

struct OnDemand {
    persistence: Arc<dyn OnDemandSessionPersistence>,
    most: usize,
    /// The one used last at the end.
    used: Vec<String>,
}

impl LoadedSessions {
    /// `None` if there is no such session. Every change is stored before it is made here, so that
    /// one which is dropped loses nothing.
    fn load(&mut self, session_id: &str) -> AgentResult<Option<&mut AgentSession>> {
        let Some(on_demand) = &mut self.on_demand else {
            return Ok(self.sessions.get_mut(session_id));
        };
        if !self.sessions.contains_key(session_id) {
            let Some(session) = on_demand.persistence.load_session(session_id)? else {
                return Ok(None);
            };
            // Otherwise it would be stored over the session that it names.
            if session.session_id != session_id || session.profile_id.trim().is_empty() {
                return Err(AgentError::new(
                    "agent.session.persistence_invalid",
                    format!("what is stored as session `{session_id}` is not that session"),
                ));
            }
            self.sessions.insert(session_id.to_owned(), session);
        }
        self.note_use(session_id);
        Ok(self.sessions.get_mut(session_id))
    }

    fn insert(&mut self, session: AgentSession) {
        let session_id = session.session_id.clone();
        self.sessions.insert(session_id.clone(), session);
        self.note_use(&session_id);
    }

    /// Reads the session again when it is used next, if that is possible.
    fn forget(&mut self, session_id: &str) {
        if let Some(on_demand) = &mut self.on_demand {
            on_demand.used.retain(|used| used != session_id);
            self.sessions.remove(session_id);
        }
    }

    fn note_use(&mut self, session_id: &str) {
        let Some(on_demand) = &mut self.on_demand else {
            return;
        };
        on_demand.used.retain(|used| used != session_id);
        on_demand.used.push(session_id.to_owned());
        while on_demand.used.len() > on_demand.most {
            self.sessions.remove(&on_demand.used.remove(0));
        }
    }
}

#[derive(Clone)]
pub struct SessionStore {
    inner: Arc<SessionStoreInner>,
}

struct SessionStoreInner {
    next_id: AtomicU64,
    next_subscriber: AtomicU64,
    sessions: Mutex<LoadedSessions>,
    subscribers: Mutex<SessionEventSubscribers>,
    persistence: Option<Arc<dyn SessionPersistence>>,
}

pub struct SessionEventSubscription {
    store: SessionStore,
    session_id: String,
    subscriber_id: u64,
    receiver: Receiver<Vec<AgentEventEnvelope>>,
}

impl SessionEventSubscription {
    pub fn next_timeout(&self, timeout: Duration) -> AgentResult<Option<Vec<AgentEventEnvelope>>> {
        match self.receiver.recv_timeout(timeout) {
            Ok(events) => Ok(Some(events)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(AgentError::new(
                "agent.session.event_stream_closed",
                "session event stream closed before the subscription was dropped",
            )),
        }
    }
}

impl Drop for SessionEventSubscription {
    fn drop(&mut self) {
        let Ok(mut subscribers) = self.store.inner.subscribers.lock() else {
            return;
        };
        let Some(session_subscribers) = subscribers.get_mut(&self.session_id) else {
            return;
        };
        session_subscribers.remove(&self.subscriber_id);
        if session_subscribers.is_empty() {
            subscribers.remove(&self.session_id);
        }
    }
}

impl Default for SessionStore {
    fn default() -> Self {
        Self {
            inner: Arc::new(SessionStoreInner::default()),
        }
    }
}

impl Default for SessionStoreInner {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(0),
            next_subscriber: AtomicU64::new(0),
            sessions: Mutex::default(),
            subscribers: Mutex::new(BTreeMap::new()),
            persistence: None,
        }
    }
}

impl SessionStore {
    pub fn with_persistence(persistence: Arc<dyn SessionPersistence>) -> AgentResult<Self> {
        let loaded = persistence.load()?;
        let mut sessions = BTreeMap::new();
        let mut next_id = 0;
        for session in loaded {
            if session.session_id.trim().is_empty() || session.profile_id.trim().is_empty() {
                return Err(AgentError::invalid_input(
                    "persisted sessions require non-empty session_id and profile_id",
                ));
            }
            if sessions
                .insert(session.session_id.clone(), session)
                .is_some()
            {
                return Err(AgentError::invalid_input(
                    "persisted session ids must be unique",
                ));
            }
        }
        for session_id in sessions.keys() {
            next_id = next_id.max(number_of(session_id));
        }
        let sessions = LoadedSessions {
            sessions,
            on_demand: None,
        };
        Ok(Self::with(sessions, next_id, persistence))
    }

    /// Reads a session when it is used and holds at most `most` of them. One that cannot be read
    /// fails when it is used, and is not replaced.
    pub fn on_demand(
        persistence: Arc<dyn OnDemandSessionPersistence>,
        most: usize,
    ) -> AgentResult<Self> {
        let ids = persistence.session_ids()?;
        let next_id = ids.iter().map(|id| number_of(id)).max().unwrap_or(0);
        let sessions = LoadedSessions {
            sessions: BTreeMap::new(),
            on_demand: Some(OnDemand {
                persistence: persistence.clone(),
                most: most.max(1),
                used: Vec::new(),
            }),
        };
        Ok(Self::with(sessions, next_id, persistence))
    }

    fn with(
        sessions: LoadedSessions,
        next_id: u64,
        persistence: Arc<dyn SessionPersistence>,
    ) -> Self {
        Self {
            inner: Arc::new(SessionStoreInner {
                next_id: AtomicU64::new(next_id),
                next_subscriber: AtomicU64::new(0),
                sessions: Mutex::new(sessions),
                subscribers: Mutex::new(BTreeMap::new()),
                persistence: Some(persistence),
            }),
        }
    }

    pub fn create(&self, request: AgentSessionCreateRequest) -> AgentResult<AgentSession> {
        if request.profile_id.trim().is_empty() {
            return Err(AgentError::invalid_input("profile_id is required"));
        }
        let session_id = match request.session_id {
            Some(session_id) if session_id.trim().is_empty() => {
                return Err(AgentError::invalid_input("session_id must not be empty"));
            }
            Some(session_id) => session_id,
            None => {
                let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
                format!("agent-session-{id}")
            }
        };
        let mut sessions = self
            .inner
            .sessions
            .lock()
            .expect("session store mutex poisoned");
        if let Some(existing) = sessions.load(&session_id)? {
            if existing.profile_id == request.profile_id {
                return Ok(existing.clone());
            }
            return Err(AgentError::invalid_input(format!(
                "session `{session_id}` already belongs to profile `{}`",
                existing.profile_id
            )));
        }
        let mut session = AgentSession::new(
            session_id.clone(),
            request.profile_id,
            session_resource_ref(SESSION_OWNER_ID, &session_id),
            session_cell_ref(SESSION_OWNER_ID, &session_id),
        );
        session.title = request.title;
        self.persist(&session)?;
        sessions.insert(session.clone());
        Ok(session)
    }

    pub fn get(&self, request: AgentSessionGetRequest) -> AgentResult<AgentSession> {
        self.inner
            .sessions
            .lock()
            .expect("session store mutex poisoned")
            .load(&request.session_id)?
            .cloned()
            .ok_or_else(|| {
                AgentError::not_found(format!("session `{}` not found", request.session_id))
            })
    }

    pub fn append(&self, request: AgentSessionAppendRequest) -> AgentResult<AgentSession> {
        let session_id = request.session_id.clone();
        let appended_events = request.events.clone();
        let mut sessions = self
            .inner
            .sessions
            .lock()
            .expect("session store mutex poisoned");
        let session = sessions.load(&request.session_id)?.ok_or_else(|| {
            AgentError::not_found(format!("session `{}` not found", request.session_id))
        })?;
        // Validate before mutating so a rejected append leaves the session as is.
        let mut expected = session.next_event_sequence;
        for event in &request.events {
            expected = expected.saturating_add(1);
            if event.session_id != session.session_id || event.sequence != expected {
                return Err(AgentError::new(
                    "agent.session.event_sequence",
                    "session events must be contiguous and bind the target session",
                ));
            }
        }
        // Append in place instead of cloning the whole transcript; undo the
        // tail if persistence fails so memory never runs ahead of storage.
        let (message_len, event_len) = (session.messages.len(), session.events.len());
        let (next_event_sequence, turn_count) = (session.next_event_sequence, session.turn_count);
        session.messages.extend(request.messages);
        session.events.extend(request.events);
        session.next_event_sequence = expected;
        if request.advance_turn {
            session.turn_count += 1;
        }
        if let Err(error) = self.persist(session) {
            session.messages.truncate(message_len);
            session.events.truncate(event_len);
            session.next_event_sequence = next_event_sequence;
            session.turn_count = turn_count;
            // The storage may hold another state than the one that was read.
            sessions.forget(&session_id);
            return Err(error);
        }
        let updated = session.clone();
        drop(sessions);
        self.publish_events(&session_id, &appended_events);
        Ok(updated)
    }

    pub fn subscribe_events(
        &self,
        session_id: &str,
        after_sequence: u64,
    ) -> AgentResult<SessionEventSubscription> {
        let mut sessions = self
            .inner
            .sessions
            .lock()
            .expect("session store mutex poisoned");
        let replay = sessions
            .load(session_id)?
            .ok_or_else(|| AgentError::not_found(format!("session `{session_id}` not found")))?
            .events
            .iter()
            .filter(|event| event.sequence > after_sequence)
            .cloned()
            .collect::<Vec<_>>();
        let subscriber_id = self
            .inner
            .next_subscriber
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let (sender, receiver) = mpsc::channel();
        self.inner
            .subscribers
            .lock()
            .expect("session subscriber mutex poisoned")
            .entry(session_id.to_string())
            .or_default()
            .insert(subscriber_id, sender.clone());
        drop(sessions);
        if !replay.is_empty() {
            let _ = sender.send(replay);
        }
        Ok(SessionEventSubscription {
            store: self.clone(),
            session_id: session_id.to_string(),
            subscriber_id,
            receiver,
        })
    }

    fn publish_events(&self, session_id: &str, events: &[AgentEventEnvelope]) {
        if events.is_empty() {
            return;
        }
        let mut subscribers = self
            .inner
            .subscribers
            .lock()
            .expect("session subscriber mutex poisoned");
        let Some(session_subscribers) = subscribers.get_mut(session_id) else {
            return;
        };
        session_subscribers.retain(|_, sender| sender.send(events.to_vec()).is_ok());
        if session_subscribers.is_empty() {
            subscribers.remove(session_id);
        }
    }

    pub fn snapshot(&self, request: AgentSessionSnapshotRequest) -> AgentResult<AgentSession> {
        self.get(AgentSessionGetRequest {
            session_id: request.session_id,
        })
    }

    pub fn fork(&self, request: AgentSessionForkRequest) -> AgentResult<AgentSession> {
        if request.source_session_id.trim().is_empty()
            || request.target_session_id.trim().is_empty()
        {
            return Err(AgentError::invalid_input(
                "source_session_id and target_session_id are required",
            ));
        }
        let mut sessions = self
            .inner
            .sessions
            .lock()
            .expect("session store mutex poisoned");
        if sessions.load(&request.target_session_id)?.is_some() {
            return Err(AgentError::invalid_input(format!(
                "session `{}` already exists",
                request.target_session_id
            )));
        }
        let source = sessions.load(&request.source_session_id)?.ok_or_else(|| {
            AgentError::not_found(format!("session `{}` not found", request.source_session_id))
        })?;
        let mut forked = AgentSession::new(
            request.target_session_id.clone(),
            source.profile_id.clone(),
            session_resource_ref(SESSION_OWNER_ID, &request.target_session_id),
            session_cell_ref(SESSION_OWNER_ID, &request.target_session_id),
        );
        forked.title = request.title.or_else(|| source.title.clone());
        let (messages, events, turn_count, next_event_sequence) = request
            .through_turn_id
            .as_deref()
            .map(|turn_id| session_through_turn(source, turn_id))
            .transpose()?
            .unwrap_or_else(|| {
                (
                    source.messages.clone(),
                    source.events.clone(),
                    source.turn_count,
                    source.next_event_sequence,
                )
            });
        forked.messages = messages;
        forked.turn_count = turn_count;
        forked.events = events
            .iter()
            .cloned()
            .map(|mut event| {
                event.session_id = request.target_session_id.clone();
                event
            })
            .collect();
        forked.next_event_sequence = next_event_sequence;
        self.persist(&forked)?;
        sessions.insert(forked.clone());
        Ok(forked)
    }

    fn persist(&self, session: &AgentSession) -> AgentResult<()> {
        if let Some(persistence) = &self.inner.persistence {
            persistence.store(session)?;
        }
        Ok(())
    }
}

fn number_of(session_id: &str) -> u64 {
    session_id
        .strip_prefix("agent-session-")
        .and_then(|id| id.parse().ok())
        .unwrap_or(0)
}

fn session_through_turn(
    source: &AgentSession,
    through_turn_id: &str,
) -> AgentResult<(Vec<AgentMessage>, Vec<AgentEventEnvelope>, u64, u64)> {
    let through_turn_id = through_turn_id.trim();
    if through_turn_id.is_empty() {
        return Err(AgentError::invalid_input(
            "through_turn_id must not be empty",
        ));
    }
    let next_event_sequence = source
        .events
        .iter()
        .filter(|event| event.meta.turn_id.as_deref() == Some(through_turn_id))
        .map(|event| event.sequence)
        .max()
        .ok_or_else(|| AgentError::not_found(format!("turn `{through_turn_id}` not found")))?;
    let events = source
        .events
        .iter()
        .filter(|event| event.sequence <= next_event_sequence)
        .cloned()
        .collect::<Vec<_>>();
    let turn_count = events
        .iter()
        .filter(|event| matches!(event.event, AgentEvent::UserMessage { .. }))
        .count() as u64;
    if turn_count == 0 {
        return Err(AgentError::invalid_input(format!(
            "turn `{through_turn_id}` has no user-message boundary"
        )));
    }
    let mut seen_user_messages = 0_u64;
    let mut messages = Vec::new();
    for message in &source.messages {
        if message.role == AgentRole::User {
            if seen_user_messages == turn_count {
                break;
            }
            seen_user_messages = seen_user_messages.saturating_add(1);
        }
        messages.push(message.clone());
    }
    if seen_user_messages != turn_count {
        return Err(AgentError::invalid_input(format!(
            "turn `{through_turn_id}` transcript boundary is incomplete"
        )));
    }
    Ok((messages, events, turn_count, next_event_sequence))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mutsuki_agent_contracts::AgentEventMeta;

    #[derive(Default)]
    struct MemoryPersistence {
        sessions: Mutex<BTreeMap<String, AgentSession>>,
        fail_store: std::sync::atomic::AtomicBool,
    }

    impl SessionPersistence for MemoryPersistence {
        fn load(&self) -> AgentResult<Vec<AgentSession>> {
            Ok(self.sessions.lock().unwrap().values().cloned().collect())
        }

        fn store(&self, session: &AgentSession) -> AgentResult<()> {
            if self.fail_store.load(std::sync::atomic::Ordering::Acquire) {
                return Err(AgentError::new(
                    "agent.session.persistence_failed",
                    "injected persistence failure",
                ));
            }
            self.sessions
                .lock()
                .unwrap()
                .insert(session.session_id.clone(), session.clone());
            Ok(())
        }
    }

    #[test]
    fn explicit_migration_session_id_is_idempotent_and_profile_bound() {
        let store = SessionStore::default();
        let request = AgentSessionCreateRequest {
            session_id: Some("agentkit-from-legacy:claude:session-1".into()),
            profile_id: "coding".into(),
            title: Some("Migrated".into()),
        };
        let created = store.create(request.clone()).unwrap();
        let replayed = store.create(request).unwrap();
        assert_eq!(created.session_id, replayed.session_id);
        assert_eq!(created.resource, replayed.resource);

        let conflict = store
            .create(AgentSessionCreateRequest {
                session_id: Some(created.session_id),
                profile_id: "different".into(),
                title: None,
            })
            .unwrap_err();
        assert_eq!(conflict.code, "agent.invalid_input");
    }

    impl OnDemandSessionPersistence for MemoryPersistence {
        fn session_ids(&self) -> AgentResult<Vec<String>> {
            Ok(self.sessions.lock().unwrap().keys().cloned().collect())
        }

        fn load_session(&self, session_id: &str) -> AgentResult<Option<AgentSession>> {
            if session_id == UNREADABLE {
                return Err(AgentError::new(
                    "agent.session.persistence_invalid",
                    "injected damage",
                ));
            }
            Ok(self.sessions.lock().unwrap().get(session_id).cloned())
        }
    }

    const UNREADABLE: &str = "unreadable";

    fn create(store: &SessionStore, session_id: Option<&str>) -> AgentResult<AgentSession> {
        store.create(AgentSessionCreateRequest {
            session_id: session_id.map(str::to_owned),
            profile_id: "coding".into(),
            title: None,
        })
    }

    fn say(store: &SessionStore, session_id: &str, text: String) -> AgentResult<AgentSession> {
        store.append(AgentSessionAppendRequest {
            session_id: session_id.into(),
            messages: vec![AgentMessage::user(text)],
            events: Vec::new(),
            advance_turn: true,
        })
    }

    fn get(store: &SessionStore, session_id: &str) -> AgentResult<AgentSession> {
        store.get(AgentSessionGetRequest {
            session_id: session_id.into(),
        })
    }

    fn fork(store: &SessionStore, source: &str, target: &str) -> AgentResult<AgentSession> {
        store.fork(AgentSessionForkRequest {
            source_session_id: source.into(),
            target_session_id: target.into(),
            title: None,
            through_turn_id: None,
        })
    }

    fn record(store: &SessionStore, session_id: &str, sequence: u64) -> AgentResult<AgentSession> {
        let event = AgentEventEnvelope {
            session_id: session_id.into(),
            sequence,
            meta: Default::default(),
            event: mutsuki_agent_contracts::AgentEvent::TurnState {
                turn_id: "turn".into(),
                status: "running".into(),
            },
        };
        store.append(AgentSessionAppendRequest {
            session_id: session_id.into(),
            messages: Vec::new(),
            events: vec![event],
            advance_turn: false,
        })
    }

    #[test]
    fn an_on_demand_store_keeps_few_sessions_and_all_their_content() {
        let persistence = Arc::new(MemoryPersistence::default());
        let store = SessionStore::on_demand(persistence.clone(), 2).unwrap();
        let ids: Vec<String> = (0..5).map(|index| format!("session-{index}")).collect();
        for id in &ids {
            create(&store, Some(id)).unwrap();
        }
        std::thread::scope(|scope| {
            for id in &ids {
                let store = &store;
                scope.spawn(move || {
                    for round in 0..20 {
                        say(store, id, format!("{id} {round}")).unwrap();
                    }
                });
            }
        });

        for id in &ids {
            let session = get(&store, id).unwrap();
            let said: Vec<String> = (0..20).map(|round| format!("{id} {round}")).collect();
            let texts = session.messages.iter().map(|message| &message.content);
            assert!(texts.eq(&said));
            assert_eq!(session.turn_count, 20);
        }
        assert_eq!(store.inner.sessions.lock().unwrap().sessions.len(), 2);

        let forked = fork(&store, &ids[0], "forked").unwrap();
        assert_eq!(forked.messages.len(), 20);
        let again = fork(&store, &ids[0], &ids[1]);
        assert!(again.is_err(), "a session that is not in memory exists too");

        let numbered = create(&store, None).unwrap().session_id;
        let reopened = SessionStore::on_demand(persistence, 2).unwrap();
        assert_ne!(create(&reopened, None).unwrap().session_id, numbered);
        assert_eq!(get(&reopened, "forked").unwrap(), forked);
    }

    #[test]
    fn a_session_that_cannot_be_read_is_not_replaced_and_harms_no_other() {
        let persistence = Arc::new(MemoryPersistence::default());
        let damaged = AgentSession::new(
            UNREADABLE,
            "coding",
            session_resource_ref(UNREADABLE, SESSION_OWNER_ID),
            session_cell_ref(UNREADABLE, SESSION_OWNER_ID),
        );
        persistence.store(&damaged).unwrap();
        let store = SessionStore::on_demand(persistence.clone(), 2).unwrap();
        create(&store, Some("other")).unwrap();

        for refused in [
            create(&store, Some(UNREADABLE)),
            say(&store, UNREADABLE, "hello".into()),
            get(&store, UNREADABLE),
            fork(&store, UNREADABLE, "forked"),
            fork(&store, "other", UNREADABLE),
            store
                .subscribe_events(UNREADABLE, 0)
                .map(|_| damaged.clone()),
        ] {
            assert_eq!(
                refused.unwrap_err().code,
                "agent.session.persistence_invalid"
            );
        }

        assert_eq!(persistence.sessions.lock().unwrap()[UNREADABLE], damaged);
        assert_eq!(get(&store, "missing").unwrap_err().code, "agent.not_found");
        assert_eq!(say(&store, "other", "hi".into()).unwrap().messages.len(), 1);
    }

    #[test]
    fn content_that_names_another_session_is_not_stored_over_it() {
        let persistence = Arc::new(MemoryPersistence::default());
        let store = SessionStore::on_demand(persistence.clone(), 2).unwrap();
        let healthy = create(&store, Some("b")).unwrap();
        let mut nameless = create(&store, Some("c")).unwrap();
        nameless.profile_id.clear();
        let mut stored = persistence.sessions.lock().unwrap();
        stored.insert("a".into(), healthy.clone());
        stored.insert("c".into(), nameless);
        drop(stored);

        let store = SessionStore::on_demand(persistence.clone(), 2).unwrap();
        for id in ["a", "c"] {
            let refused = say(&store, id, "hello".into()).unwrap_err();
            assert_eq!(refused.code, "agent.session.persistence_invalid");
        }

        assert_eq!(persistence.sessions.lock().unwrap()["b"], healthy);
        assert_eq!(get(&store, "b").unwrap(), healthy);
    }

    #[test]
    fn a_subscriber_gets_every_event_of_a_session_that_was_dropped_in_between() {
        let store = SessionStore::on_demand(Arc::new(MemoryPersistence::default()), 1).unwrap();
        create(&store, Some("first")).unwrap();
        let subscription = store.subscribe_events("first", 0).unwrap();
        record(&store, "first", 1).unwrap();
        create(&store, Some("second")).unwrap();

        let refused = record(&store, "first", 1).unwrap_err();
        assert_eq!(refused.code, "agent.session.event_sequence");
        record(&store, "first", 2).unwrap();

        for sequence in [1, 2] {
            let events = subscription.next_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(events.unwrap()[0].sequence, sequence);
        }
    }

    #[test]
    fn a_session_that_could_not_be_stored_is_read_again() {
        let persistence = Arc::new(MemoryPersistence::default());
        let store = SessionStore::on_demand(persistence.clone(), 2).unwrap();
        create(&store, Some("chat")).unwrap();
        let elsewhere = SessionStore::on_demand(persistence.clone(), 2).unwrap();
        record(&elsewhere, "chat", 1).unwrap();
        let fail = |fails| {
            let fail_store = &persistence.fail_store;
            fail_store.store(fails, Ordering::Release);
        };

        fail(true);
        say(&store, "chat", "lost".into()).unwrap_err();
        fail(false);

        assert_eq!(record(&store, "chat", 2).unwrap().events.len(), 2);
        assert!(get(&store, "chat").unwrap().messages.is_empty());
    }

    #[test]
    fn persistence_restores_transcript_events_and_fork_lineage() {
        let persistence = Arc::new(MemoryPersistence::default());
        let store = SessionStore::with_persistence(persistence.clone()).unwrap();
        let session = store
            .create(AgentSessionCreateRequest {
                session_id: Some("session-1".into()),
                profile_id: "coding".into(),
                title: None,
            })
            .unwrap();
        let event = mutsuki_agent_contracts::AgentEventEnvelope {
            session_id: session.session_id.clone(),
            sequence: 1,
            meta: Default::default(),
            event: mutsuki_agent_contracts::AgentEvent::TurnState {
                turn_id: "turn-1".into(),
                status: "completed".into(),
            },
        };
        store
            .append(AgentSessionAppendRequest {
                session_id: session.session_id.clone(),
                messages: vec![mutsuki_agent_contracts::AgentMessage::user("hello")],
                events: vec![event],
                advance_turn: true,
            })
            .unwrap();

        let restored = SessionStore::with_persistence(persistence).unwrap();
        let snapshot = restored
            .snapshot(AgentSessionSnapshotRequest {
                session_id: session.session_id.clone(),
            })
            .unwrap();
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.events.len(), 1);
        assert_eq!(snapshot.next_event_sequence, 1);
        let fork = restored
            .fork(AgentSessionForkRequest {
                source_session_id: session.session_id,
                target_session_id: "session-2".into(),
                title: None,
                through_turn_id: None,
            })
            .unwrap();
        assert_eq!(fork.messages.len(), 1);
        assert_eq!(fork.events[0].session_id, "session-2");
    }

    #[test]
    fn fork_can_stop_at_a_durable_turn_boundary() {
        let store = SessionStore::default();
        let session = store
            .create(AgentSessionCreateRequest {
                session_id: Some("session-source".into()),
                profile_id: "coding".into(),
                title: None,
            })
            .unwrap();
        for (sequence, turn_id, content) in [(1, "turn-1", "first"), (2, "turn-2", "second")] {
            store
                .append(AgentSessionAppendRequest {
                    session_id: session.session_id.clone(),
                    messages: vec![
                        AgentMessage::user(content),
                        AgentMessage::assistant(format!("answer-{content}")),
                    ],
                    events: vec![AgentEventEnvelope {
                        session_id: session.session_id.clone(),
                        sequence,
                        meta: AgentEventMeta::new(format!("event-{sequence}"), "turn")
                            .with_turn(turn_id),
                        event: AgentEvent::UserMessage {
                            turn_id: turn_id.into(),
                            content: content.into(),
                            metadata: None,
                        },
                    }],
                    advance_turn: true,
                })
                .unwrap();
        }

        let fork = store
            .fork(AgentSessionForkRequest {
                source_session_id: session.session_id,
                target_session_id: "session-fork".into(),
                title: None,
                through_turn_id: Some("turn-1".into()),
            })
            .unwrap();
        assert_eq!(fork.turn_count, 1);
        assert_eq!(fork.messages.len(), 2);
        assert_eq!(fork.messages[0].content, "first");
        assert_eq!(fork.events.len(), 1);
        assert_eq!(fork.events[0].session_id, "session-fork");
        assert_eq!(fork.next_event_sequence, 1);
    }

    #[test]
    fn persistence_failure_does_not_publish_partial_transcript_state() {
        let persistence = Arc::new(MemoryPersistence::default());
        let store = SessionStore::with_persistence(persistence.clone()).unwrap();
        let session = store
            .create(AgentSessionCreateRequest {
                session_id: Some("session-1".into()),
                profile_id: "coding".into(),
                title: None,
            })
            .unwrap();
        persistence
            .fail_store
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(
            store
                .append(AgentSessionAppendRequest {
                    session_id: session.session_id.clone(),
                    messages: vec![mutsuki_agent_contracts::AgentMessage::user("lost")],
                    events: Vec::new(),
                    advance_turn: true,
                })
                .is_err()
        );
        assert!(
            store
                .get(AgentSessionGetRequest {
                    session_id: session.session_id,
                })
                .unwrap()
                .messages
                .is_empty()
        );
    }

    #[test]
    fn event_subscription_delivers_committed_events_and_replays_from_sequence() {
        let store = SessionStore::default();
        let session = store
            .create(AgentSessionCreateRequest {
                session_id: Some("session-stream".into()),
                profile_id: "coding".into(),
                title: None,
            })
            .unwrap();
        let subscription = store.subscribe_events(&session.session_id, 0).unwrap();
        let event = |sequence, status: &str| AgentEventEnvelope {
            session_id: session.session_id.clone(),
            sequence,
            meta: Default::default(),
            event: mutsuki_agent_contracts::AgentEvent::TurnState {
                turn_id: "turn-1".into(),
                status: status.into(),
            },
        };
        store
            .append(AgentSessionAppendRequest {
                session_id: session.session_id.clone(),
                messages: Vec::new(),
                events: vec![event(1, "running")],
                advance_turn: false,
            })
            .unwrap();
        assert_eq!(
            subscription
                .next_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap()[0]
                .sequence,
            1
        );
        drop(subscription);
        store
            .append(AgentSessionAppendRequest {
                session_id: session.session_id.clone(),
                messages: Vec::new(),
                events: vec![event(2, "completed")],
                advance_turn: true,
            })
            .unwrap();
        let resumed = store.subscribe_events(&session.session_id, 1).unwrap();
        assert_eq!(
            resumed
                .next_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap()[0]
                .sequence,
            2
        );
    }
}
