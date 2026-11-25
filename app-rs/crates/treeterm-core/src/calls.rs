//! Serving the calls that programs on a daemon's host make (`treeterm-daemon mcp`). What is
//! asked and answered is the caller's and the app's business.

use futures::StreamExt as _;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use treeterm_proto::treeterm::{CallAnswer, CallEvent, CallReply, CallRequest, Empty, call_answer, call_event};

use crate::daemon::{ApiError, server_stream};
use crate::rt::{Rt, Sub};
use crate::transport::DaemonClient;

/// A call to answer.
pub struct Call {
    pub request: CallRequest,
    id: u64,
    answers: mpsc::UnboundedSender<CallAnswer>,
}

impl Call {
    /// The caller may be gone, or the daemon: then nobody is told.
    pub fn answer(self, body: Vec<u8>) {
        answer(&self.answers, self.id, call_answer::Answer::Reply(CallReply { body }));
    }
}

fn answer(answers: &mpsc::UnboundedSender<CallAnswer>, id: u64, answer: call_answer::Answer) {
    if answers.send(CallAnswer { id, answer: Some(answer) }).is_err() {
        tracing::debug!(id, "a call was answered too late");
    }
}

/// Rings are answered here, on tokio: the app is there.
pub(crate) fn serve(rt: &Rt, mut client: DaemonClient) -> Sub<Result<Call, ApiError>> {
    let (answers, rx) = mpsc::unbounded_channel();
    let events = server_stream(async move { client.serve_calls(UnboundedReceiverStream::new(rx)).await });
    rt.subscribe(events.filter_map(move |event| futures::future::ready(told(event, &answers))))
}

fn told(
    event: Result<CallEvent, ApiError>,
    answers: &mpsc::UnboundedSender<CallAnswer>,
) -> Option<Result<Call, ApiError>> {
    let CallEvent { id, event } = match event {
        Ok(event) => event,
        Err(error) => return Some(Err(error)),
    };
    match event {
        Some(call_event::Event::Ring(Empty {})) => {
            answer(answers, id, call_answer::Answer::Taken(Empty {}));
            None
        }
        Some(call_event::Event::Request(request)) => Some(Ok(Call { request, id, answers: answers.clone() })),
        None => {
            tracing::warn!("ignoring a call event of a kind this client does not know (newer daemon?)");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rings_are_taken_and_requests_answered() {
        let (answers, mut rx) = mpsc::unbounded_channel();
        let event = |event| Ok(CallEvent { id: 7, event });
        assert!(told(event(Some(call_event::Event::Ring(Empty {}))), &answers).is_none());
        assert_eq!(rx.try_recv().unwrap(), CallAnswer { id: 7, answer: Some(call_answer::Answer::Taken(Empty {})) });
        assert!(told(event(None), &answers).is_none());
        assert!(rx.try_recv().is_err());
        let request = CallRequest { workspace_id: "w".into(), ..CallRequest::default() };
        let call = told(event(Some(call_event::Event::Request(request.clone()))), &answers).unwrap().unwrap();
        assert_eq!(call.request, request);
        call.answer(b"yes".to_vec());
        let reply = call_answer::Answer::Reply(CallReply { body: b"yes".to_vec() });
        assert_eq!(rx.try_recv().unwrap(), CallAnswer { id: 7, answer: Some(reply) });

        let late = told(event(Some(call_event::Event::Request(request))), &answers).unwrap().unwrap();
        drop(rx);
        late.answer(Vec::new());
        assert!(told(Err(ApiError::Protocol("x")), &answers).unwrap().is_err());
    }
}
