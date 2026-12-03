//! Drive the real Windows console reader from a separate ConPTY process.
use std::collections::HashMap;
use std::time::Instant;

use crossterm::event::{KeyEventKind, KeyModifiers};
use savfox_utils::pty::spawn_pty_process;

use super::*;

const CHILD: &str = "SAVFOX_TUI_CONPTY_TEST_CHILD";
const TEST: &str = "tui::windows_console::tests::framed_paste_and_editor_handoff_in_conpty";

fn mark(text: &str) {
    writeln!(io::stdout().lock(), "{text}").unwrap();
}

fn next_input() -> Event {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(
            event::poll(deadline.saturating_duration_since(Instant::now())).unwrap(),
            "input timed out"
        );
        match event::read().unwrap() {
            event @ Event::Paste(_) => return event,
            Event::Key(key) if key.kind == KeyEventKind::Press => return Event::Key(key),
            _ => {}
        }
    }
}

async fn check_child() {
    let (_, original) = console_mode().unwrap();
    let original_vt = original & ENABLE_VIRTUAL_TERMINAL_INPUT;
    // A host that does not answer the probes must stay in native input mode.
    start_with(|| Ok(None)).unwrap();
    assert_eq!(console_mode().unwrap().1 & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
    restore().unwrap();
    assert_eq!(
        console_mode().unwrap().1 & ENABLE_VIRTUAL_TERMINAL_INPUT,
        original_vt
    );

    let mut tui = crate::tui::Tui::new(crate::tui::init().unwrap());
    assert_ne!(console_mode().unwrap().1 & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
    mark("@partial@");
    assert!(matches!(next_input(), Event::Key(k) if k.code == KeyCode::Char('g')));
    let rejected = tui
        .with_restored(crate::tui::RestoreMode::KeepRaw, || async {
            Err::<(), _>(color_eyre::eyre::eyre!("editor unexpectedly launched"))
        })
        .await
        .unwrap_err();
    assert_eq!(
        rejected.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    mark("@finish@");
    assert_eq!(next_input(), Event::Paste("one\rtwo".into()));
    assert!(
        matches!(next_input(), Event::Key(k) if k.code == KeyCode::Enter && k.modifiers == KeyModifiers::SHIFT)
    );

    mark("@before@");
    assert!(event::poll(Duration::from_secs(3)).unwrap());
    tui.with_restored(crate::tui::RestoreMode::KeepRaw, || async {
        assert_eq!(
            console_mode().unwrap().1 & ENABLE_VIRTUAL_TERMINAL_INPUT,
            original_vt
        );
        Ok(())
    })
    .await
    .unwrap();
    let mut stream = tui.event_stream();
    assert!(
        matches!(stream.next_for_app(false).await, Some(crate::tui::TuiEvent::Paste(text)) if text == "queued")
    );
    // No queued Enter reaches the returned draft.
    let next_press = |mut stream: crate::tui::event_stream::TuiEventStream<_>| async move {
        loop {
            if let Some(crate::tui::TuiEvent::Key(key)) = stream.next_for_app(false).await
                && key.kind == KeyEventKind::Press
            {
                return key;
            }
        }
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(80), next_press(tui.event_stream()))
            .await
            .is_err()
    );
    mark("@fresh@");
    let key = next_press(tui.event_stream()).await;
    assert_eq!(
        (key.code, key.modifiers),
        (KeyCode::Enter, KeyModifiers::NONE)
    );
    crate::tui::restore().unwrap();
    assert_eq!(
        console_mode().unwrap().1 & ENABLE_VIRTUAL_TERMINAL_INPUT,
        original_vt
    );
    mark("@done@");
}

#[tokio::test]
async fn framed_paste_and_editor_handoff_in_conpty() {
    if std::env::var_os(CHILD).is_some() {
        check_child().await;
        return;
    }
    if !savfox_utils::pty::conpty_supported() {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let env = HashMap::from([
        (CHILD.into(), "1".into()),
        ("SystemRoot".into(), std::env::var("SystemRoot").unwrap()),
    ]);
    let mut process = spawn_pty_process(
        exe.to_str().unwrap(),
        &["--exact".into(), TEST.into(), "--nocapture".into()],
        exe.parent().unwrap(),
        &env,
        &None,
    )
    .await
    .unwrap();
    let writer = process.session.writer_sender();
    let steps: &[(&str, &[u8])] = &[
        ("@partial@", b"g\x1b[200~one"),
        ("@finish@", b"\rtwo\x1b[201~\x1b[13;28;13;1;16;1_"),
        ("@before@", b"\x1b[200~queued\x1b[201~\r"),
        ("@fresh@", b"\r"),
        ("@done@", b""),
    ];
    let mut transcript = String::new();
    let mut step = 0;
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        while let Ok(bytes) = process.output_rx.recv().await {
            transcript.push_str(&String::from_utf8_lossy(&bytes));
            if transcript.contains(steps[step].0) {
                let input = steps[step].1;
                step += 1;
                if step == steps.len() {
                    break;
                }
                writer.send(input.to_vec()).await.unwrap();
            }
        }
    })
    .await;
    assert!(
        result.is_ok() && step == steps.len(),
        "ConPTY stopped at step {step}: {transcript:?}"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), process.exit_rx)
            .await
            .unwrap()
            .unwrap(),
        0
    );
}
