use wasip3::http::types::{ErrorCode, Fields, Request, Response};
use wasip3::{spawn_local, wit_future, wit_stream};

struct Guest;
wasip3::http::service::export!(Guest);

impl wasip3::exports::http::handler::Guest for Guest {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let path = request.get_path_with_query();
        let (mut writer, reader) = wit_stream::new();
        let (trailers, result) = wit_future::new(|| Ok(None));
        drop(trailers);
        let (response, _) = Response::new(Fields::new(), Some(reader), result);
        spawn_local(async move {
            if path.as_deref() == Some("/?stream") {
                assert!(writer.write_all(b"first".to_vec()).await.is_empty());
                wasip3::clocks::monotonic_clock::wait_for(35_000_000_000).await;
            }
            let body = if path.as_deref() == Some("/?uid") {
                std::env::var("POD_UID").expect("downward API")
            } else {
                "Hello, WASI!".to_owned()
            };
            assert!(writer.write_all(body.into_bytes()).await.is_empty());
        });
        Ok(response)
    }
}
