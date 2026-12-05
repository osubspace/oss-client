//! The log's lines, written to the error output by a thread of their own.
//!
//! On Windows the client is a console program, and a line written to a console
//! waits for it: while text is being selected in the console window, every write
//! is held until the selection ends. Written from the game's thread, as the zone's
//! security check writes one every couple of minutes, that held the game. Here the
//! logger only puts each finished line on a queue, and this thread writes them, in
//! the order they came.

use std::io::Write;
use std::sync::OnceLock;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

/// What the thread is handed.
enum Line {
    Text(Vec<u8>),
    /// Answer on this once everything before it is written.
    Flush(Sender<()>),
}

/// The queue to the thread, once it has started.
static QUEUE: OnceLock<Sender<Line>> = OnceLock::new();

/// The longest [`flush`] waits for a console that is holding its writes, so that
/// a crash or an exit is never held up for good by a selection left open.
const FLUSH_WAIT: Duration = Duration::from_secs(2);

/// What the logger writes into: a record arrives as writes followed by a flush,
/// and goes onto the queue whole at the flush.
pub(crate) struct Pipe {
    tx: Sender<Line>,
    record: Vec<u8>,
}

impl Write for Pipe {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.record.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.record.is_empty() {
            let line = Line::Text(std::mem::take(&mut self.record));
            self.tx
                .send(line)
                .map_err(|_| std::io::Error::other("the log's thread has stopped"))?;
        }
        Ok(())
    }
}

/// Starts the thread, writing to the error output with `colors` as a terminal
/// there takes them, and returns what the logger should write into. `None` if a
/// thread could not be had, or one is running already: the logger then writes to
/// the error output itself, as it did.
pub(crate) fn start(colors: anstream::ColorChoice) -> Option<Pipe> {
    let (tx, rx) = channel::<Line>();
    QUEUE.set(tx.clone()).ok()?;
    std::thread::Builder::new()
        .name("log".into())
        .spawn(move || {
            let mut out = anstream::AutoStream::new(std::io::stderr(), colors);
            for line in rx {
                match line {
                    Line::Text(text) => {
                        let _ = out.write_all(&text);
                        let _ = out.flush();
                    }
                    Line::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        })
        .ok()?;
    Some(Pipe {
        tx,
        record: Vec::new(),
    })
}

/// Waits, for two seconds at most, until every line logged so far has been
/// written. Before the program ends, and before anything else is written to the
/// error output, so that it comes after the lines logged before it.
pub fn flush() {
    let Some(tx) = QUEUE.get() else {
        return;
    };
    let (done, written) = channel();
    if tx.send(Line::Flush(done)).is_ok() {
        let _ = written.recv_timeout(FLUSH_WAIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record written in pieces reaches the thread whole, once, at the flush
    /// that ends it; a flush with nothing written sends nothing.
    #[test]
    fn a_record_goes_on_the_queue_whole() {
        let (tx, rx) = channel();
        let mut pipe = Pipe {
            tx,
            record: Vec::new(),
        };
        pipe.write_all(b"[INFO  game] ").unwrap();
        pipe.write_all(b"security check\n").unwrap();
        assert!(rx.try_recv().is_err(), "nothing before the flush");
        pipe.flush().unwrap();
        pipe.flush().unwrap();
        match rx.try_recv() {
            Ok(Line::Text(text)) => assert_eq!(text, b"[INFO  game] security check\n"),
            _ => panic!("one whole record"),
        }
        assert!(rx.try_recv().is_err(), "and only one");
    }
}
