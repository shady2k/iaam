//! One process-wide subscriber for the tests that read the operator's log.
//!
//! Tests run in threads of one process and a callsite's interest is cached for
//! that process. A test that owns a scoped subscriber for its own writer lets a
//! neighbouring test with no subscriber cache `Interest::never()` for the same
//! callsite. This module installs one global subscriber instead; a test's
//! [`Log`] enters a span carrying its own buffer, and the subscriber writes only
//! the events inside that span to it. The span follows the work into blocking
//! workers, so their lines reach the same buffer.

use std::cell::RefCell;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, Once};

use tracing::{Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Filter, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

const CAPTURE_SPAN: &str = "iaam_test_log_capture";

#[derive(Clone)]
struct Capture {
    buffer: Arc<Mutex<Vec<u8>>>,
    max_level: Level,
}

struct BufferHandle(Capture);

impl Clone for BufferHandle {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

thread_local! {
    static PENDING: RefCell<Option<Capture>> = const { RefCell::new(None) };
    static STACK: RefCell<Vec<Option<Capture>>> = const { RefCell::new(Vec::new()) };
}

fn active() -> Option<Capture> {
    STACK.with(|stack| stack.borrow().last().cloned().flatten())
}

/// Remembers which capture span, if any, owns each span so events on the same
/// thread and on blocking workers that entered it reach the test's buffer.
struct Track;

impl<S> Layer<S> for Track
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        let Some(span) = ctx.span(id) else { return };
        let capture = if attrs.metadata().name() == CAPTURE_SPAN {
            PENDING.with(|pending| pending.borrow_mut().take())
        } else {
            span.parent()
                .and_then(|parent| parent.extensions().get::<BufferHandle>().cloned())
                .map(|handle| handle.0)
        };
        if let Some(capture) = capture {
            span.extensions_mut().insert(BufferHandle(capture));
        }
    }

    fn on_enter(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        let capture = ctx
            .span(id)
            .and_then(|span| span.extensions().get::<BufferHandle>().cloned())
            .map(|handle| handle.0);
        STACK.with(|stack| stack.borrow_mut().push(capture));
    }

    fn on_exit(&self, _id: &tracing::span::Id, _ctx: Context<'_, S>) {
        STACK.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Formats an event only while a capture span is active and allows its level.
struct CaptureOnly;

impl<S> Filter<S> for CaptureOnly
where
    S: Subscriber,
{
    fn enabled(&self, metadata: &Metadata<'_>, _ctx: &Context<'_, S>) -> bool {
        if metadata.is_span() {
            return metadata.name() == CAPTURE_SPAN
                || active().is_some_and(|capture| *metadata.level() <= capture.max_level);
        }
        active().is_some_and(|capture| *metadata.level() <= capture.max_level)
    }
}

#[derive(Clone, Copy)]
struct ActiveWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ActiveWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        *self
    }
}

impl Write for ActiveWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(capture) = active() {
            capture
                .buffer
                .lock()
                .expect("log buffer")
                .extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn install_global() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let subscriber = tracing_subscriber::registry().with(Track).with(
            tracing_subscriber::fmt::layer()
                .with_writer(ActiveWriter)
                .with_ansi(false)
                .without_time()
                .with_filter(CaptureOnly),
        );
        tracing::subscriber::set_global_default(subscriber)
            .expect("no other test in this binary installs a global subscriber");
        // A callsite hit before this point may have cached `never` with no
        // subscriber present; evaluate them again now that one is installed.
        tracing::callsite::rebuild_interest_cache();
    });
}

/// A test's capture buffer, entered on its span for the duration of the test.
pub struct Log {
    span: tracing::Span,
    entered: RefCell<Option<tracing::span::EnteredSpan>>,
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl Log {
    /// Starts capturing this thread's events at or above `max_level`, including
    /// work that carries the current span into a blocking worker.
    pub fn capture(max_level: Level) -> Self {
        install_global();
        // A callsite first hit while the global subscriber installs may have
        // cached `never` after the one-time rebuild; refresh before each test.
        tracing::callsite::rebuild_interest_cache();
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let capture = Capture {
            buffer: buffer.clone(),
            max_level,
        };
        PENDING.with(|pending| *pending.borrow_mut() = Some(capture));
        let span = tracing::info_span!(CAPTURE_SPAN);
        assert!(
            PENDING.with(|pending| pending.borrow_mut().take().is_none()),
            "the global test subscriber did not see the capture span"
        );
        let entered = span.clone().entered();
        Self {
            span,
            entered: RefCell::new(Some(entered)),
            buffer,
        }
    }

    /// Polls `future` inside this capture's span without keeping the span
    /// entered on the thread while the future is suspended. Work the runtime
    /// polls in the meantime, such as a gateway task, writes outside it.
    pub fn scope<F: std::future::Future>(&self, future: F) -> tracing::instrument::Instrumented<F> {
        use tracing::Instrument;
        future.instrument(self.span.clone())
    }

    /// Everything captured so far.
    pub fn text(&self) -> String {
        String::from_utf8(self.buffer.lock().expect("log buffer").clone())
            .expect("UTF-8 tracing output")
    }

    /// Stops capturing further lines; the text already captured stays.
    pub fn stop(&self) {
        self.entered.borrow_mut().take();
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        self.stop();
    }
}
