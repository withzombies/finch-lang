//! A server must outlast a burst that uses up every file descriptor.
#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const PROGRAM: &str = r#"
import http
import io
import tasks

func crowd(_ address: String) -> Int {
    var held: [io.Socket] = []
    while held.count < 200, let socket = io.Socket.connect(address).ok() { held = held.appending(socket) }
    // Leave the server unable to accept for a while, then let everyone go.
    tasks.sleep(milliseconds: 100)
    for socket in held { socket.close() }
    return held.count
}

func healthy(_ url: String) -> Bool {
    let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
    for _ in 0..<100 {
        if let reply = client.get(url).ok() { return reply.status == 200 }
        tasks.sleep(milliseconds: 50)
    }
    return false
}

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder().get("/health") { _ in http.Response.ok("ready") }.build()?
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 100)?
    let address = f"127.0.0.1:{server.localPort()}"
    let stop = tasks.Cancellation()
    par let serving = server.serve(router, until: stop)
    let connected = crowd(address)
    precondition(connected > 5 && connected < 200)
    precondition(healthy(f"http://{address}/health"))
    stop.cancel()
    serving?
    print("served")
    return .ok(())
}
"#;

#[test]
fn running_out_of_descriptors_only_delays_the_server() {
    let (_dir, binary) = common::build_finch_profile("http_server_limits", PROGRAM, true);
    let mut limited = Command::new("sh");
    limited
        .args(["-c", "ulimit -n 64 && exec \"$0\""])
        .arg(&binary);
    let run = common::run_bounded(&mut limited, Duration::from_secs(60));
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "served\n");
}
