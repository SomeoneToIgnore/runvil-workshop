//! A stalled browser send is canceled within the bounded cleanup.

use super::*;

#[tokio::test]
async fn a_stalled_browser_send_is_canceled_within_the_relay_deadline() {
    let probe = RelayReleaseProbe::default();
    let gateway = spawn_gateway(
        Router::new()
            .route("/v1/realtime", get(send_frames_until_the_relay_lets_go))
            .with_state(probe.clone()),
    )
    .await;
    let server = TestServer::spawn(&gateway);
    let (mut socket, _) =
        tokio_tungstenite::connect_async(server.ws_url("/v1/realtime?intent=transcription"))
            .await
            .expect("the Workshop Realtime socket upgrades");
    // The browser reads nothing until the relay lets go: a read would make
    // room for the stalled send, which could then finish inside the deadline.
    tokio::time::timeout(RECV_TIMEOUT, probe.wait_for_release())
        .await
        .expect("the relay gives up on a browser that never reads");

    // The frames the sockets took before the stall can arrive whole, so the
    // test counts frames instead of checking the first one.
    let mut frames = 0;
    loop {
        let next = tokio::time::timeout(RECV_TIMEOUT, socket.next())
            .await
            .expect("the released browser socket ends");
        match next {
            Some(Ok(ClientMessage::Binary(_))) => frames += 1,
            Some(Ok(ClientMessage::Close(_)) | Err(_)) | None => break,
            Some(Ok(_)) => {}
        }
    }
    assert!(
        frames < STALL_FRAMES,
        "the stalled send is canceled before peer reads can release it: \
         {frames} of {STALL_FRAMES} frames reached the browser"
    );
}
