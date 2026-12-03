//! Read editor-return color replies through Crossterm so keys and bracketed paste keep their
//! framing.
use std::collections::VecDeque;
use std::io;

use crossterm::event::{Event, TerminalEvent};
use crossterm::style::Color;
use futures::{Stream, StreamExt};

use crate::terminal_probe::DefaultColors;

#[cfg(unix)]
pub(super) async fn refresh(input: &mut VecDeque<io::Result<Event>>) -> Option<DefaultColors> {
    use std::io::Write;

    use crossterm::event::TerminalEventStream;

    let mut events = TerminalEventStream::default();
    let deadline = tokio::time::Instant::now() + crate::terminal_probe::DEFAULT_TIMEOUT;
    // Finish pending input before sending a query. The same reader owns split keys and pastes.
    while !events.prepare_color_query() {
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        match tokio::time::timeout_at(deadline, events.next())
            .await
            .ok()??
        {
            Ok(TerminalEvent::Input(event)) => input.push_back(Ok(event)),
            Err(error) => {
                input.push_back(Err(error));
                return None;
            }
            _ => {}
        }
    }
    {
        let mut out = io::stdout().lock();
        out.write_all(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[?2031$p")
            .ok()?;
        out.flush().ok()?;
    }
    collect(&mut events, input, deadline).await
}

async fn collect(
    events: &mut (impl Stream<Item = io::Result<TerminalEvent>> + Unpin),
    input: &mut VecDeque<io::Result<Event>>,
    deadline: tokio::time::Instant,
) -> Option<DefaultColors> {
    let (mut fg, mut bg) = (None, None);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, events.next())
            .await
            .ok()??
        {
            Ok(TerminalEvent::Color {
                slot,
                color: Some(Color::Rgb { r, g, b }),
            }) => {
                match slot {
                    10 => fg = Some((r, g, b)),
                    11 => bg = Some((r, g, b)),
                    _ => {}
                }
                if let (Some(fg), Some(bg)) = (fg, bg) {
                    return Some(DefaultColors { fg, bg });
                }
            }
            Ok(TerminalEvent::Input(event)) => input.push_back(Ok(event)),
            // The mode report terminates this batch, even if a color was missing.
            Ok(TerminalEvent::ColorSchemeReporting(_)) => break,
            Err(error) => {
                input.push_back(Err(error));
                break;
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;

    fn reply(slot: u8, value: u8) -> io::Result<TerminalEvent> {
        Ok(TerminalEvent::Color {
            slot,
            color: Some(Color::Rgb {
                r: value,
                g: value,
                b: value,
            }),
        })
    }

    #[tokio::test]
    async fn editor_palette_keeps_input_order_and_accepts_reversed_replies() {
        let key = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let paste = Event::Paste("\x1b]11;rgb:ff/ff/ff\x07".into());
        let mut events = futures::stream::iter([
            Ok(TerminalEvent::Input(key.clone())),
            reply(11, 17),
            Ok(TerminalEvent::Input(paste.clone())),
            reply(10, 238),
        ]);
        let mut input = VecDeque::new();
        assert_eq!(
            collect(
                &mut events,
                &mut input,
                tokio::time::Instant::now() + Duration::from_secs(1)
            )
            .await,
            Some(DefaultColors {
                fg: (238, 238, 238),
                bg: (17, 17, 17)
            })
        );
        assert_eq!(
            input.into_iter().collect::<io::Result<Vec<_>>>().unwrap(),
            vec![key, paste]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn editor_palette_incomplete_replies_expire_without_losing_input() {
        let key = Event::Key(KeyCode::Char('x').into());
        let mut events =
            futures::stream::iter([reply(10, 238), Ok(TerminalEvent::Input(key.clone()))])
                .chain(futures::stream::pending());
        let mut input = VecDeque::new();
        let start = tokio::time::Instant::now();
        let budget = Duration::from_millis(100);
        assert_eq!(collect(&mut events, &mut input, start + budget).await, None);
        assert_eq!(start.elapsed(), budget);
        assert_eq!(input.pop_front().unwrap().unwrap(), key);
    }
}
