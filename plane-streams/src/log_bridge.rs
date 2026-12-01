// SPDX-License-Identifier: Apache-2.0
//! Coded tracing events forwarded to the host, copied from plane-llm's host bridge.
use busbar_plugin_sdk::host::{level, HostExt};
use std::cell::RefCell;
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
    /// The dispatcher a plane call displaced, while the call runs under the bridge ([`within`]).
    static OUTER: RefCell<Option<tracing::Dispatch>> = const { RefCell::new(None) };
    /// The plane's own lines a piece raised on a linked image, held until the piece returns
    /// ([`within`]). `None` outside a piece, and in a loaded image, whose lines go to the host as
    /// they are raised.
    static HELD: RefCell<Option<Vec<Held>>> = const { RefCell::new(None) };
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

/// Run `f` under `bridge`, the plane's [`LogBridge`]. A linked image shares core's `tracing`, so the
/// line core's log sink writes for a host log the plane makes during `f` (a rendered cut's 7113,
/// say) is dispatched to the bridge. The bridge hands such a line, one that is not the plane's own,
/// to the dispatcher `f` displaced, so it reaches core's log once; sent back to the host it would be
/// dropped, because `tracing` dispatches nothing from inside a subscriber's event.
///
/// For the same reason the plane's own lines (a bridge's 7111 or 7117) cannot be sent to the host
/// from inside the bridge's event on a linked image: core's log sink would write them from inside
/// it, and `tracing` would drop them. So a piece on a linked image holds them, and they go to the
/// host once `f` has returned (or unwound) and the displaced dispatcher is the default again. The
/// hold is the piece's own: opened here, released here, and never outliving the call. A loaded
/// image, whose own copy of `tracing` displaced no real dispatcher, sends them as they are raised.
pub fn within<R>(bridge: &tracing::Dispatch, f: impl FnOnce() -> R) -> R {
    let outer = tracing::dispatcher::get_default(tracing::Dispatch::clone);
    let holds = real(&outer) && HELD.with(|slot| slot.borrow().is_none());
    if holds {
        HELD.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
    }
    let _restore = Restore {
        outer: OUTER.with(|slot| slot.replace(Some(outer))),
        holds,
    };
    tracing::dispatcher::with_default(bridge, f)
}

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
