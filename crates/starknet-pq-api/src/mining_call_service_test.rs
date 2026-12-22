use hyper::body::{Body, Bytes, Frame};
use tokio::time::Instant;

use super::*;
use crate::mining_server::MINING_REQUEST_TIMEOUT;

struct NoMiningCalls;

impl MiningCalls for NoMiningCalls {
    fn call<'a>(&'a self, _method: &'a str, _params: Vec<Value>) -> CallFuture<'a> {
        Box::pin(async { Err(method_not_found()) })
    }
}

#[test]
fn an_answer_with_a_body_is_json_and_one_without_says_nothing_of_it() {
    let with_body = response(StatusCode::OK, b"{}".to_vec());
    assert_eq!(with_body.status(), StatusCode::OK);
    assert_eq!(
        with_body
            .headers()
            .get(CONTENT_TYPE)
            .map(HeaderValue::as_bytes),
        Some(&b"application/json"[..])
    );
    let without_body = response(StatusCode::PAYLOAD_TOO_LARGE, Vec::new());
    assert_eq!(without_body.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(without_body.headers().get(CONTENT_TYPE), None);
}

#[tokio::test]
async fn a_body_that_is_too_long_or_is_no_call_is_counted_by_its_reason() {
    let counters = Arc::new(MiningCounters::default());
    let mut service = MiningCallService {
        calls: Arc::new(NoMiningCalls),
        max_request_bytes: 32,
        request_timeout: MINING_REQUEST_TIMEOUT,
        counters: Arc::clone(&counters),
    };
    let mut status_of_body = async |body: &str| {
        let request = HttpRequest::new(HttpBody::from(body.to_string()));
        service.call(request).await.unwrap().status()
    };

    // 33 bytes, one over the limit.
    let too_long = format!(r#"{{"id":1,"method":"{}"}}"#, "m".repeat(13));
    assert_eq!(too_long.len(), 33);
    assert_eq!(
        status_of_body(&too_long).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(counters.counts().refusals, [0, 0, 1, 0, 0]);

    // Text that is not JSON, a batch, and an object with no method.
    assert_eq!(
        status_of_body("not json").await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(status_of_body("[]").await, StatusCode::BAD_REQUEST);
    assert_eq!(status_of_body(r#"{"id":1}"#).await, StatusCode::BAD_REQUEST);
    assert_eq!(counters.counts().refusals, [0, 3, 1, 0, 0]);

    // A call is counted as no refusal, whatever its method.
    assert_eq!(
        status_of_body(r#"{"id":1,"method":"none"}"#).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(counters.counts().refusals, [0, 3, 1, 0, 0]);
}

/// A request body whose bytes arrive `delay` after it is first read.
struct LateBody {
    arrival: Pin<Box<tokio::time::Sleep>>,
    bytes: Option<Bytes>,
}

impl LateBody {
    fn after(delay: Duration) -> HttpBody {
        HttpBody::new(Self {
            arrival: Box::pin(tokio::time::sleep(delay)),
            bytes: Some(Bytes::from_static(br#"{"id":1,"method":"none"}"#)),
        })
    }
}

impl Body for LateBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.arrival.as_mut().poll(context).is_pending() {
            return Poll::Pending;
        }
        Poll::Ready(self.bytes.take().map(|bytes| Ok(Frame::data(bytes))))
    }
}

#[tokio::test(start_paused = true)]
async fn a_body_that_arrives_within_the_time_limit_is_read_and_a_later_one_is_an_error() {
    let counters = Arc::new(MiningCounters::default());
    let mut service = MiningCallService {
        calls: Arc::new(NoMiningCalls),
        max_request_bytes: 1_024,
        request_timeout: MINING_REQUEST_TIMEOUT,
        counters: Arc::clone(&counters),
    };
    let last_millisecond = MINING_REQUEST_TIMEOUT - Duration::from_millis(1);

    let started = Instant::now();
    let in_time = service
        .call(HttpRequest::new(LateBody::after(last_millisecond)))
        .await
        .unwrap();
    assert_eq!(in_time.status(), StatusCode::NOT_FOUND);
    assert_eq!(started.elapsed(), last_millisecond);

    // One millisecond more, and the wait ends at the limit, with the error that closes
    // the connection.
    let started = Instant::now();
    let late = service
        .call(HttpRequest::new(LateBody::after(
            MINING_REQUEST_TIMEOUT + Duration::from_millis(1),
        )))
        .await;
    assert_eq!(
        late.err().map(|error| error.to_string()),
        Some("the request's body did not arrive in time".to_string())
    );
    assert_eq!(started.elapsed(), MINING_REQUEST_TIMEOUT);
    // The late one alone is counted, as timed out.
    assert_eq!(counters.counts().refusals, [0, 0, 0, 1, 0]);
}
