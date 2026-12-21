// SPDX-License-Identifier: Apache-2.0
//! Coded tracing events forwarded to the host, copied from plane-llm's host bridge.
use busbar_plugin_sdk::host::{level, HostExt};
use std::cell::{Cell, RefCell};
use std::fmt::{self, Write as _};
/// THE LOG BRIDGE: a `tracing` subscriber over the host the instance was opened with. The plane runs
/// each call inside it ([`within`]), so a codec warn reaches core's log under the calling instance,
/// and a coded one (`diag = <number>`, a number of [`crate::reply::ERRORS`]) carries that number.
/// Spans are not kept.
pub struct LogBridge {
    host: &'static dyn HostLog,
}

/// The host's log calls, object-safe: what the bridge needs of the host the instance was opened with.
trait HostLog: Send + Sync {
    fn line(&self, at: u32, number: Option<u16>, message: &str);
    fn enabled(&self, at: u32) -> bool;
}

impl<H: HostExt + Send + Sync> HostLog for H {
    fn line(&self, at: u32, number: Option<u16>, message: &str) {
        match number {
            Some(number) => self.log_error(at, number, message),
            None => self.log(at, message),
        }
    }

    fn enabled(&self, at: u32) -> bool {
        self.log_enabled(at)
    }
}

impl LogBridge {
    /// The bridge over `host`, as a dispatcher.
    #[must_use]
    pub fn dispatch(host: &'static (impl HostExt + Send + Sync)) -> tracing::Dispatch {
        tracing::Dispatch::new(LogBridge { host })
    }
}

thread_local! {
    /// The host bound to the plane call currently running on this thread ([`within`]).
    static ACTIVE: Cell<Option<&'static dyn HostLog>> = const { Cell::new(None) };
    /// The dispatcher a plane call displaced, while a cold log event runs under the bridge (`emit`).
    static OUTER: RefCell<Option<tracing::Dispatch>> = const { RefCell::new(None) };
    /// The plane's own lines a piece raised on a linked image, held until the cold log event
    /// returns (`emit`). `None` outside a cold log event, and in a loaded image, whose lines go
    /// to the host as they are raised.
    static HELD: RefCell<Option<Vec<Held>>> = const { RefCell::new(None) };
}

/// Restores the previously active plane host when [`within`] returns or unwinds.
struct Reset(Option<&'static dyn HostLog>);

impl Drop for Reset {
    fn drop(&mut self) {
        ACTIVE.with(|slot| slot.set(self.0));
    }
}

/// One of the plane's own lines, as the host takes it.
struct Held {
    host: &'static dyn HostLog,
    at: u32,
    number: Option<u16>,
    message: String,
}

impl Held {
    /// Hand the line to the host: with its declared number, where it has one.
    fn send(self) {
        self.host.line(self.at, self.number, &self.message);
    }

    /// Hold the line where the running piece holds the plane's own lines, or send it now where
    /// none does (a loaded image, or a line raised outside a piece).
    fn hold_or_send(self) {
        let unheld = HELD.with(|slot| match slot.borrow_mut().as_mut() {
            Some(held) => {
                held.push(self);
                None
            }
            None => Some(self),
        });
        if let Some(line) = unheld {
            line.send();
        }
    }
}

/// Puts the previously displaced dispatcher back when a call under the bridge returns or unwinds,
/// then, for the piece that opened the hold, sends the plane's own lines it held.
struct Restore {
    outer: Option<tracing::Dispatch>,
    /// Whether this call opened the hold ([`HELD`]): it, not a call nested in it, releases it.
    holds: bool,
}

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.outer.take();
        OUTER.with(|slot| *slot.borrow_mut() = previous);
        if self.holds {
            let held = HELD.with(|slot| slot.borrow_mut().take());
            for line in held.into_iter().flatten() {
                line.send();
            }
        }
    }
}

/// Bind `bridge`'s host in thread-local storage for the duration of `f`, without installing a
/// scoped `tracing` dispatcher on the hot path. Cold log sites (`plane_warn!`, `plane_debug!`)
/// enter `tracing::dispatcher::with_default` only when a diagnostic actually fires and the host
/// has that level enabled, avoiding cross-core global atomic contention on every streaming frame.
#[inline]
pub fn within<R>(bridge: &tracing::Dispatch, f: impl FnOnce() -> R) -> R {
    let host = bridge.downcast_ref::<LogBridge>().map(|lb| lb.host);
    let _reset = Reset(ACTIVE.with(|slot| slot.replace(host)));
    f()
}

/// Run one cold tracing event under the active plane host's [`LogBridge`], or under the ambient
/// tracing subscriber when called outside [`within`] (unit tests).
///
/// A linked image shares core's `tracing`, so the line core's log sink writes for a host log the
/// plane makes during `f` is dispatched to the bridge and handed to the displaced dispatcher. The
/// plane's own lines are held until `f` returns and the displaced dispatcher is restored, then
/// flushed to the host. A loaded image, whose own copy of `tracing` displaced no real dispatcher,
/// sends them immediately.
#[cold]
#[inline(never)]
pub(crate) fn emit(at: u32, f: impl FnOnce()) {
    let Some(host) = ACTIVE.with(Cell::get) else {
        f();
        return;
    };
    if !host.enabled(at) {
        return;
    }
    let bridge = tracing::Dispatch::new(LogBridge { host });
    let outer = tracing::dispatcher::get_default(tracing::Dispatch::clone);
    let holds = real(&outer) && HELD.with(|slot| slot.borrow().is_none());
    if holds {
        HELD.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
    }
    let _restore = Restore {
        outer: OUTER.with(|slot| slot.replace(Some(outer))),
        holds,
    };
    tracing::dispatcher::with_default(&bridge, f);
}

/// Emit a cold plane `warn!` event routed through the active host's [`LogBridge`].
macro_rules! plane_warn {
    ($($arg:tt)*) => {
        $crate::log_bridge::emit(::busbar_plugin_sdk::host::level::WARN, || {
            ::tracing::warn!($($arg)*);
        })
    };
}

/// Emit a cold plane `debug!` event routed through the active host's [`LogBridge`].
macro_rules! plane_debug {
    ($($arg:tt)*) => {
        $crate::log_bridge::emit(::busbar_plugin_sdk::host::level::DEBUG, || {
            ::tracing::debug!($($arg)*);
        })
    };
}

pub(crate) use {plane_debug, plane_warn};

/// Whether `event` was written by the plane's own crate, not by core.
fn own(event: &tracing::Event<'_>) -> bool {
    event
        .metadata()
        .target()
        .strip_prefix(env!("CARGO_CRATE_NAME"))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
}

/// Whether `dispatch` is a real dispatcher: core's, for a linked image, or a test harness's. Not
/// the bridge, and not the no-op one a loaded image's own copy of `tracing` defaults to.
fn real(dispatch: &tracing::Dispatch) -> bool {
    !dispatch.is::<LogBridge>() && !dispatch.is::<tracing::subscriber::NoSubscriber>()
}

/// The dispatcher a line that is not the plane's own goes to: the one the running call displaced,
/// where that is a real one (core's, for a linked image, or a test harness's). `None` in a loaded
/// image, whose own copy of `tracing` has no dispatcher but the bridge.
fn displaced() -> Option<tracing::Dispatch> {
    OUTER.with(|slot| slot.borrow().as_ref().filter(|d| real(d)).cloned())
}

/// The host level of a `tracing` level.
fn level_of(l: &tracing::Level) -> u32 {
    match *l {
        tracing::Level::ERROR => level::ERROR,
        tracing::Level::WARN => level::WARN,
        tracing::Level::INFO => level::INFO,
        tracing::Level::DEBUG => level::DEBUG,
        _ => level::TRACE,
    }
}

/// One event's text and declared number, collected field by field.
#[derive(Default)]
struct Line {
    message: String,
    fields: String,
    diag: Option<u64>,
}

impl Line {
    fn field(&mut self, name: &str, value: fmt::Arguments<'_>) {
        let _ = write!(self.fields, " {name}={value}");
    }
}

impl tracing::field::Visit for Line {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "diag" {
            self.diag = Some(value);
        } else {
            self.field(field.name(), format_args!("{value}"));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.field(field.name(), format_args!("{value}"));
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.field(field.name(), format_args!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for LogBridge {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        self.host.enabled(level_of(metadata.level()))
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if !own(event) {
            if let Some(outer) = displaced() {
                if outer.enabled(event.metadata()) {
                    outer.event(event);
                }
                return;
            }
        }
        let mut line = Line::default();
        event.record(&mut line);
        line.message.push_str(&line.fields);
        let at = level_of(event.metadata().level());
        let declared = line
            .diag
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| crate::reply::ERRORS.binary_search(n).is_ok());
        Held {
            host: self.host,
            at,
            number: declared,
            message: line.message,
        }
        .hold_or_send();
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Capture {
        enabled: bool,
        lines: Mutex<Vec<(u32, Option<u16>, String)>>,
    }

    impl HostLog for Capture {
        fn line(&self, at: u32, number: Option<u16>, message: &str) {
            self.lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((at, number, message.to_owned()));
        }

        fn enabled(&self, _at: u32) -> bool {
            self.enabled
        }
    }

    #[test]
    fn plane_warn_routes_coded_event_to_active_host_without_hot_dispatcher() {
        static HOST: Capture = Capture {
            enabled: true,
            lines: Mutex::new(Vec::new()),
        };
        let bridge = tracing::Dispatch::new(LogBridge { host: &HOST });
        within(&bridge, || {
            plane_warn!(
                diag = u64::from(crate::reply::BRIDGE_OVERFLOW),
                "carrier audio exceeded the setup queue"
            );
        });
        let lines = HOST
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, level::WARN);
        assert_eq!(lines[0].1, Some(crate::reply::BRIDGE_OVERFLOW));
        assert!(lines[0]
            .2
            .contains("carrier audio exceeded the setup queue"));
    }
}
