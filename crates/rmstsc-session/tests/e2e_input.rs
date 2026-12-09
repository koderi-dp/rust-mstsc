//! End-to-end input tests: keyboard input from the window side reaches a real RDP server through
//! the supervisor and the IronRDP adapter.
#![allow(clippy::unwrap_used)]

mod support;

use std::time::Duration;

use ironrdp_input::{Database, Operation, Scancode};
use rmstsc_resilience::{Backoff, Limits, ReconnectController};
use rmstsc_session::{IronRdpEngine, SessionEvent, SessionInput, Supervisor, input_channel};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// PC/AT set-1 scancode of the `A` key.
const KEY_A: u8 = 0x1E;

#[tokio::test]
async fn keyboard_reaches_the_server() {
    timeout(Duration::from_secs(60), async {
        let server = support::spawn_test_server().await.unwrap();
        let engine = IronRdpEngine::new(&support::target(server.addr, "pass")).unwrap();
        let (input, source) = input_channel(64);
        let supervisor =
            Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
        let (tx, mut rx) = mpsc::channel(256);
        let close = CancellationToken::new();
        let task = tokio::spawn(supervisor.run(tx, close.clone()));

        while let Some(ev) = rx.recv().await {
            if matches!(ev, SessionEvent::Connected) {
                break;
            }
        }
        // Keep draining events so the supervisor never waits on a full channel.
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

        let mut db = Database::new();
        let a = Scancode::from_u8(false, KEY_A);
        assert!(input.send(SessionInput::FastPath(db.apply([Operation::KeyPressed(a)]))));
        assert!(input.send(SessionInput::FastPath(db.apply([Operation::KeyReleased(a)]))));

        loop {
            if server.keys.lock().unwrap().as_slice() == [(KEY_A, true), (KEY_A, false)] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        close.cancel();
        drop(task.await);
        drop(drain.await);
    })
    .await
    .expect("the server never received the key press and release");
}
