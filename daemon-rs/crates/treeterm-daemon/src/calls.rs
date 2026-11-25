//! Calls: what programs on this host ask an app that is connected. The daemon passes them on
//! without reading them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt as _};
use tonic::Status;
use treeterm_proto::treeterm::{CallAnswer, CallEvent, CallReply, CallRequest, Empty, call_answer, call_event};

/// How long an app has to take a call that rings.
pub const RING_TIMEOUT: Duration = Duration::from_secs(5);

/// What an app that serves calls is sent.
pub type Events = ReceiverStream<Result<CallEvent, Status>>;

#[derive(Clone, Default)]
pub struct Calls {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    /// In the order they connected.
    servers: Vec<Server>,
}

/// An app that serves calls.
struct Server {
    id: u64,
    events: mpsc::Sender<Result<CallEvent, Status>>,
    /// By call.
    waiting: HashMap<u64, Waiting>,
}

/// A caller that waits for a server.
struct Waiting {
    /// Until the call is taken.
    taken: Option<oneshot::Sender<()>>,
    reply: oneshot::Sender<CallReply>,
}

/// A call at one server. Dropping it (the caller may go) stops waiting.
struct Placed {
    calls: Calls,
    server: u64,
    id: u64,
    events: mpsc::Sender<Result<CallEvent, Status>>,
    reply: oneshot::Receiver<CallReply>,
}

impl Drop for Placed {
    fn drop(&mut self) {
        if let Some(server) = self.calls.lock().server(self.server) {
            server.waiting.remove(&self.id);
        }
    }
}

impl Inner {
    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn server(&mut self, id: u64) -> Option<&mut Server> {
        self.servers.iter_mut().find(|server| server.id == id)
    }
}

impl Calls {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("nothing panics with the calls")
    }

    /// Serve calls until `answers` ends, or nobody reads the events any more.
    pub fn serve(&self, answers: impl Stream<Item = Result<CallAnswer, Status>> + Send + 'static) -> Events {
        let (events, rx) = mpsc::channel(64);
        let id = {
            let mut inner = self.lock();
            let id = inner.new_id();
            inner.servers.push(Server { id, events: events.clone(), waiting: HashMap::new() });
            id
        };
        tracing::info!(server = id, "calls are served");
        let calls = self.clone();
        tokio::spawn(async move {
            let mut answers = std::pin::pin!(answers);
            loop {
                tokio::select! {
                    () = events.closed() => break,
                    answer = answers.next() => match answer {
                        Some(Ok(answer)) => calls.answered(id, answer),
                        Some(Err(_)) | None => break,
                    },
                }
            }
            calls.lock().servers.retain(|server| server.id != id);
            tracing::info!(server = id, "calls are no longer served");
        });
        ReceiverStream::new(rx)
    }

    fn answered(&self, server: u64, answer: CallAnswer) {
        let mut inner = self.lock();
        let Some(server) = inner.server(server) else { return };
        match answer.answer {
            Some(call_answer::Answer::Taken(Empty {})) => {
                let taken = server.waiting.get_mut(&answer.id).and_then(|waiting| waiting.taken.take());
                if let Some(taken) = taken {
                    taken.send(()).ok(); // it may just have given up
                }
            }
            Some(call_answer::Answer::Reply(reply)) => {
                if let Some(waiting) = server.waiting.remove(&answer.id) {
                    waiting.reply.send(reply).ok(); // the caller may be gone
                }
            }
            None => tracing::warn!("a call was answered in a way this daemon does not know"),
        }
    }

    /// Ask the app that connected last, of those that take the call.
    pub async fn call(&self, request: CallRequest) -> Result<CallReply, Status> {
        let servers: Vec<u64> = self.lock().servers.iter().rev().map(|server| server.id).collect();
        for server in servers {
            let Some(mut placed) = self.ring(server).await else { continue };
            let event = CallEvent { id: placed.id, event: Some(call_event::Event::Request(request.clone())) };
            if placed.events.send(Ok(event)).await.is_err() {
                continue; // gone before it was told
            }
            return (&mut placed.reply).await.map_err(|_| {
                Status::aborted("TreeTerm went away before it answered: what was asked may have been done")
            });
        }
        Err(Status::unavailable(
            "No TreeTerm app is connected to this machine: nothing was done. Try again once it is",
        ))
    }

    /// `None`: the server does not take the call.
    async fn ring(&self, server: u64) -> Option<Placed> {
        let (taken_tx, taken) = oneshot::channel();
        let placed = {
            let mut inner = self.lock();
            let id = inner.new_id();
            let Server { events, waiting, .. } = inner.server(server)?;
            let (reply_tx, reply) = oneshot::channel();
            waiting.insert(id, Waiting { taken: Some(taken_tx), reply: reply_tx });
            Placed { calls: self.clone(), server, id, events: events.clone(), reply }
        };
        let ring = CallEvent { id: placed.id, event: Some(call_event::Event::Ring(Empty {})) };
        let answered = tokio::time::timeout(RING_TIMEOUT, async {
            placed.events.send(Ok(ring)).await.ok()?;
            taken.await.ok()
        });
        match answered.await {
            Ok(Some(())) => Some(placed),
            Ok(None) => None, // it just went
            Err(_) => {
                tracing::warn!(server, "a call was not taken");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    /// An app: what it is told, and how it answers.
    struct App {
        events: Events,
        answers: mpsc::Sender<Result<CallAnswer, Status>>,
    }

    impl App {
        fn new(calls: &Calls) -> Self {
            let (answers, rx) = mpsc::channel(8);
            Self { events: calls.serve(ReceiverStream::new(rx)), answers }
        }

        async fn rung(&mut self) -> u64 {
            let event = self.events.next().await.unwrap().unwrap();
            assert_eq!(event.event, Some(call_event::Event::Ring(Empty {})));
            event.id
        }

        async fn answer(&self, id: u64, answer: call_answer::Answer) {
            self.answers.send(Ok(CallAnswer { id, answer: Some(answer) })).await.unwrap();
        }

        async fn take(&mut self) -> (u64, CallRequest) {
            let id = self.rung().await;
            self.answer(id, call_answer::Answer::Taken(Empty {})).await;
            let event = self.events.next().await.unwrap().unwrap();
            assert_eq!(event.id, id);
            match event.event {
                Some(call_event::Event::Request(request)) => (id, request),
                other => panic!("{other:?}"),
            }
        }

        async fn reply(&self, id: u64, body: &str) {
            self.answer(id, call_answer::Answer::Reply(CallReply { body: body.into() })).await;
        }
    }

    fn request(body: &str) -> CallRequest {
        CallRequest { workspace_id: "w".into(), tab_id: "t".into(), body: body.into() }
    }

    fn call(calls: &Calls, body: &str) -> tokio::task::JoinHandle<Result<CallReply, Status>> {
        let (calls, request) = (calls.clone(), request(body));
        tokio::spawn(async move { calls.call(request).await })
    }

    fn waiting(calls: &Calls) -> usize {
        calls.lock().servers.iter().map(|server| server.waiting.len()).sum()
    }

    #[tokio::test]
    async fn the_app_connected_last_answers_calls_in_any_order() {
        let calls = Calls::default();
        let mut older = App::new(&calls);
        let mut app = App::new(&calls);
        let (first, second) = (call(&calls, "one"), call(&calls, "two"));
        let (a, b) = (app.rung().await, app.rung().await);
        app.answer(a, call_answer::Answer::Taken(Empty {})).await;
        app.answer(b, call_answer::Answer::Taken(Empty {})).await;
        let mut requests = HashMap::new();
        for _ in 0..2 {
            let event = app.events.next().await.unwrap().unwrap();
            let Some(call_event::Event::Request(request)) = event.event else { panic!() };
            assert_eq!((request.workspace_id.as_str(), request.tab_id.as_str()), ("w", "t"));
            requests.insert(event.id, String::from_utf8(request.body).unwrap());
        }
        app.reply(b, &format!("{}!", requests[&b])).await;
        app.reply(a, &format!("{}!", requests[&a])).await;
        let replies = [first.await.unwrap().unwrap().body, second.await.unwrap().unwrap().body];
        assert_eq!(replies, [b"one!".to_vec(), b"two!".to_vec()]);
        assert_eq!(waiting(&calls), 0);
        assert!(futures_now(&mut older.events).is_none(), "asked too");

        // Once it goes, the other one is asked.
        drop(app);
        while calls.lock().servers.len() > 1 {
            tokio::task::yield_now().await;
        }
        let asked = call(&calls, "three");
        let (id, _) = older.take().await;
        older.reply(id, "older").await;
        assert_eq!(asked.await.unwrap().unwrap().body, b"older");
    }

    fn futures_now(events: &mut Events) -> Option<Result<CallEvent, Status>> {
        events.as_mut().try_recv().ok()
    }

    #[tokio::test]
    async fn without_an_app_nothing_is_asked() {
        let refused = Calls::default().call(request("x")).await.unwrap_err();
        assert_eq!(refused.code(), Code::Unavailable);
        assert!(refused.message().contains("nothing was done"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_app_that_does_not_take_a_call_is_not_given_it() {
        let calls = Calls::default();
        let mut awake = App::new(&calls);
        let mut asleep = App::new(&calls);
        let asked = call(&calls, "once");
        let late = asleep.rung().await;
        let (id, request) = awake.take().await;
        assert_eq!(request.body, b"once");
        // It wakes up: too late.
        asleep.answer(late, call_answer::Answer::Taken(Empty {})).await;
        awake.reply(id, "done").await;
        assert_eq!(asked.await.unwrap().unwrap().body, b"done");
        assert!(futures_now(&mut asleep.events).is_none());
        assert_eq!(waiting(&calls), 0);

        // It is asked again: it may be awake by now.
        let asked = call(&calls, "again");
        let (id, _) = asleep.take().await;
        asleep.reply(id, "here").await;
        assert_eq!(asked.await.unwrap().unwrap().body, b"here");
    }

    #[tokio::test]
    async fn an_app_that_goes_with_a_call_fails_it() {
        let calls = Calls::default();
        let mut app = App::new(&calls);
        let _other = App::new(&Calls::default());
        let asked = call(&calls, "x");
        app.take().await;
        drop(app.answers);
        let failed = asked.await.unwrap().unwrap_err();
        assert_eq!(failed.code(), Code::Aborted);
        assert!(failed.message().contains("may have been done"));
        assert!(app.events.next().await.is_none(), "its stream ends");

        // Gone while it rings: as if it had not been there.
        let mut app = App::new(&calls);
        let asked = call(&calls, "x");
        app.rung().await;
        drop(app);
        assert_eq!(asked.await.unwrap().unwrap_err().code(), Code::Unavailable);
    }

    #[tokio::test]
    async fn a_caller_that_goes_is_forgotten() {
        let calls = Calls::default();
        let mut app = App::new(&calls);
        let asked = call(&calls, "x");
        let (id, _) = app.take().await;
        asked.abort();
        assert!(asked.await.unwrap_err().is_cancelled());
        assert_eq!(waiting(&calls), 0);
        // Its answers, and those that make no sense, do no harm.
        app.reply(id, "late").await;
        app.answer(99, call_answer::Answer::Taken(Empty {})).await;
        app.answers.send(Ok(CallAnswer { id, answer: None })).await.unwrap();
        let asked = call(&calls, "y");
        let (id, _) = app.take().await;
        app.reply(id, "here").await;
        assert_eq!(asked.await.unwrap().unwrap().body, b"here");
    }
}
