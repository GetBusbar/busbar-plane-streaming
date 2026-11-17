// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! A FRAME READ FOR THE METER, NOT FOR ITS PAYLOAD.
//!
//! A frame is read into an [`Arena`] lent from the reading thread's one bump arena: its objects,
//! arrays and escaped strings are laid out there, and the arena is reset and kept when the read
//! is dropped, so after the first frames a read allocates nothing.

use bumpalo::Bump;
use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;

/// The most values (every string, number, member name, object and array) one frame is read into:
/// a frame of more is not read at all, so a hostile frame of tiny members cannot be multiplied in
/// memory before anything judges it. Far above any frame a dialect writes.
pub const MAX_LITE_NODES: usize = 1 << 16;

/// One JSON value, read as a whole-frame `serde_json::Value` read takes it, with its strings
/// borrowed from the frame where they hold no escape and from the read's [`Arena`] where they
/// do; its objects and arrays live in the arena. Nothing in it owns heap memory.
#[derive(Debug)]
pub enum Lite<'a> {
    /// A string.
    Str(Cow<'a, str>),
    /// An object's members, in the order written.
    Obj(&'a [(Cow<'a, str>, Lite<'a>)]),
    /// An array.
    Arr(&'a [Lite<'a>]),
    /// JSON `null` (ProtoJSON reads a null field as unset).
    Null,
    /// A boolean.
    Bool(bool),
    /// A number, where the reader hands it as one (a reader with `serde_json/arbitrary_precision`
    /// hands it as its one-member token object instead: [`Lite::count`] reads both).
    Num(Num),
}

/// A number a reader handed as one, as the `serde_json::Number` it would read it into holds it.
#[derive(Debug, Clone, Copy)]
pub enum Num {
    /// A whole number of no sign.
    Unsigned(u64),
    /// A whole number that may be negative.
    Signed(i64),
    /// A finite float.
    Float(f64),
}

impl Num {
    /// `serde_json::Number`'s `as_u64` and `as_f64` of this number.
    fn readings(self) -> (Option<u64>, Option<f64>) {
        match self {
            Num::Unsigned(u) => (Some(u), Some(u as f64)),
            Num::Signed(i) => (u64::try_from(i).ok(), Some(i as f64)),
            Num::Float(f) => (None, Some(f)),
        }
    }
}

impl fmt::Display for Num {
    /// As `serde_json::Number` prints it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Num::Unsigned(u) => write!(f, "{u}"),
            Num::Signed(i) => write!(f, "{i}"),
            Num::Float(x) => match serde_json::Number::from_f64(x) {
                Some(n) => write!(f, "{n}"),
                None => f.write_str("null"),
            },
        }
    }
}

thread_local! {
    /// This thread's one frame-read arena, while no read holds it.
    static ARENA: Cell<Option<Bump>> = const { Cell::new(None) };
    /// The escaped head type's buffer, returned when the head is dropped.
    static HEAD_TEXT: Cell<Option<String>> = const { Cell::new(None) };
}

/// The arena one frame read lays its values out in: this thread's arena, lent for the read and
/// reset and handed back when this drops, its memory kept for the next read. A read nested in
/// another (never on dev) is lent a fresh arena of its own.
pub struct Arena(Bump);

impl Arena {
    /// This thread's arena, lent.
    #[must_use]
    pub fn lend() -> Self {
        Self(ARENA.with(Cell::take).unwrap_or_default())
    }
}

impl std::ops::Deref for Arena {
    type Target = Bump;
    fn deref(&self) -> &Bump {
        &self.0
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        let mut bump = std::mem::take(&mut self.0);
        bump.reset();
        let _ = ARENA.try_with(|slot| slot.set(Some(bump)));
    }
}

impl<'a> Lite<'a> {
    /// `frame` read whole, its values laid out in `arena`; `None` where a `Value` read of it
    /// fails, or where it holds more than [`MAX_LITE_NODES`] values.
    #[must_use]
    pub fn read_in(frame: &'a [u8], arena: &'a Bump) -> Option<Self> {
        #[cfg(test)]
        crate::counts::bump(&crate::counts::LITE_READS);
        let budget = Cell::new(MAX_LITE_NODES);
        let mut de = serde_json::Deserializer::from_slice(frame);
        let lite = LiteSeed {
            budget: &budget,
            arena,
        }
        .deserialize(&mut de)
        .ok()?;
        de.end().ok()?;
        Some(lite)
    }

    /// [`Self::read_in`] an arena of the read's own, kept for the test's life: the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn read(frame: &'a [u8]) -> Option<Self> {
        Self::read_in(frame, Box::leak(Box::new(Bump::new())))
    }

    /// The one member `key` of an object: `Err` where the object names it more than once (a reader
    /// that keeps the first and one that keeps the last would read the frame differently).
    pub fn only(&self, key: &str) -> Result<Option<&Lite<'a>>, Ambiguous> {
        let Lite::Obj(members) = self else {
            return Ok(None);
        };
        let mut named = members.iter().filter(|(k, _)| k == key).map(|(_, v)| v);
        let first = named.next();
        if named.next().is_some() {
            return Err(Ambiguous);
        }
        Ok(first)
    }

    /// The member `key` of an object, the last one written, as `Value::get` answers.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Lite<'a>> {
        match self {
            Lite::Obj(members) => members.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The string member `key` of an object; empty where there is none.
    #[must_use]
    pub fn str_at(&self, key: &str) -> &str {
        match self.get(key) {
            Some(Lite::Str(s)) => s,
            _ => "",
        }
    }

    /// An object's member names; `None` when this is not an object.
    #[must_use]
    pub fn keys(&self) -> Option<impl Iterator<Item = &str>> {
        match self {
            Lite::Obj(members) => Some(members.iter().map(|(k, _)| &**k)),
            _ => None,
        }
    }

    /// The two readings a whole-frame `serde_json::Value` read gives this value as a number
    /// (`as_u64`, `as_f64`); `None` when it is no number. A reader with
    /// `serde_json/arbitrary_precision` hands a number as its one-member token object, whose
    /// digits are read here as that feature's `Number` reads them.
    #[must_use]
    pub fn as_number(&self) -> Option<(Option<u64>, Option<f64>)> {
        match self {
            Lite::Num(n) => Some(n.readings()),
            _ => self.token_digits().map(|digits| {
                (
                    digits.parse::<u64>().ok(),
                    digits.parse::<f64>().ok().filter(|f| f.is_finite()),
                )
            }),
        }
    }

    /// The digits of a number an `arbitrary_precision` reader handed as its token object.
    fn token_digits(&self) -> Option<&str> {
        match self {
            Lite::Obj(members) => match members.first() {
                Some((k, Lite::Str(digits))) if k == NUMBER_TOKEN => Some(digits.as_ref()),
                _ => None,
            },
            _ => None,
        }
    }
}

/// The member name `serde_json/arbitrary_precision` hands a number under, as a one-member object.
const NUMBER_TOKEN: &str = "$serde_json::private::Number";

/// A value as a whole-frame `serde_json::Value` read would print it (compact; an object's members
/// in name order, the last one written under each name), cut at `.1` characters: the spelling a
/// log line names an unreadable value by, written without building the `Value`.
#[derive(Clone, Copy)]
pub struct Spelled<'l, 'a>(pub &'l Lite<'a>, pub usize);

impl fmt::Display for Spelled<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        spell(self.0, &mut Cut { f, left: self.1 })
    }
}

/// A formatter that keeps the first `left` characters written to it and drops the rest.
struct Cut<'f, 'g> {
    f: &'f mut fmt::Formatter<'g>,
    left: usize,
}

impl fmt::Write for Cut<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.left == 0 {
            return Ok(());
        }
        let end = s.char_indices().nth(self.left).map_or(s.len(), |(i, _)| i);
        let kept = &s[..end];
        self.left -= kept.chars().count();
        self.f.write_str(kept)
    }
}

/// Write `v` as `serde_json` prints the `Value` it reads it as.
fn spell(v: &Lite<'_>, w: &mut Cut<'_, '_>) -> fmt::Result {
    use fmt::Write as _;
    if w.left == 0 {
        return Ok(());
    }
    match v {
        Lite::Null => w.write_str("null"),
        Lite::Bool(b) => w.write_str(if *b { "true" } else { "false" }),
        Lite::Num(n) => write!(w, "{n}"),
        Lite::Str(s) => spell_str(s, w),
        Lite::Arr(items) => {
            w.write_char('[')?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    w.write_char(',')?;
                }
                spell(item, w)?;
            }
            w.write_char(']')
        }
        Lite::Obj(members) => {
            if let Some(digits) = v.token_digits() {
                return w.write_str(digits);
            }
            w.write_char('{')?;
            let mut prev: Option<&str> = None;
            loop {
                // The least name past `prev`, and the last member written under it.
                let mut next: Option<(&str, &Lite<'_>)> = None;
                for (k, value) in members.iter() {
                    let k: &str = k;
                    if prev.is_some_and(|p| k <= p) {
                        continue;
                    }
                    match next {
                        Some((least, _)) if k > least => {}
                        _ => next = Some((k, value)),
                    }
                }
                let Some((k, value)) = next else {
                    break;
                };
                if prev.is_some() {
                    w.write_char(',')?;
                }
                spell_str(k, w)?;
                w.write_char(':')?;
                spell(value, w)?;
                if w.left == 0 {
                    return Ok(());
                }
                prev = Some(k);
            }
            w.write_char('}')
        }
    }
}

/// Write `s` as a JSON string, escaped as `serde_json` escapes it.
fn spell_str(s: &str, w: &mut Cut<'_, '_>) -> fmt::Result {
    use fmt::Write as _;
    w.write_char('"')?;
    let mut from = 0;
    for (i, b) in s.bytes().enumerate() {
        let escape = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x09 => "\\t",
            0x0a => "\\n",
            0x0c => "\\f",
            0x0d => "\\r",
            0x00..=0x1f => "",
            _ => continue,
        };
        w.write_str(&s[from..i])?;
        if escape.is_empty() {
            write!(w, "\\u00{b:02x}")?;
        } else {
            w.write_str(escape)?;
        }
        from = i + 1;
    }
    w.write_str(&s[from..])?;
    w.write_char('"')
}

/// An object names a member more than once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ambiguous;

/// Spend one value of a frame's `budget`, or refuse the frame once it is spent.
fn spend<E: Error>(budget: &Cell<usize>) -> Result<(), E> {
    match budget.get().checked_sub(1) {
        Some(left) => {
            budget.set(left);
            Ok(())
        }
        None => Err(E::custom("a frame of more values than the meter reads")),
    }
}

/// One value read under a frame's shared budget of values ([`MAX_LITE_NODES`]), laid out in
/// the read's arena.
#[derive(Clone, Copy)]
struct LiteSeed<'b, 'a> {
    budget: &'b Cell<usize>,
    arena: &'a Bump,
}

impl<'a> DeserializeSeed<'a> for LiteSeed<'_, 'a> {
    type Value = Lite<'a>;

    fn deserialize<D: Deserializer<'a>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(LiteVisitor(self))
    }
}

struct LiteVisitor<'b, 'a>(LiteSeed<'b, 'a>);

impl LiteVisitor<'_, '_> {
    /// Spend one value of the frame's budget, or refuse the frame once it is spent.
    fn spend<E: Error>(&self) -> Result<(), E> {
        spend(self.0.budget)
    }
}

impl<'a> Visitor<'a> for LiteVisitor<'_, 'a> {
    type Value = Lite<'a>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_borrowed_str<E: Error>(self, v: &'a str) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Str(Cow::Borrowed(v)))
    }

    /// A string the reader unescaped: laid out in the arena.
    fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Str(Cow::Borrowed(self.0.arena.alloc_str(v))))
    }

    fn visit_string<E: Error>(self, v: String) -> Result<Self::Value, E> {
        self.visit_str(&v)
    }

    fn visit_bool<E: Error>(self, v: bool) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Bool(v))
    }

    fn visit_i64<E: Error>(self, v: i64) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Num(Num::Signed(v)))
    }

    fn visit_u64<E: Error>(self, v: u64) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Num(Num::Unsigned(v)))
    }

    fn visit_f64<E: Error>(self, v: f64) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        if v.is_finite() {
            Ok(Lite::Num(Num::Float(v)))
        } else {
            Err(E::custom("a number JSON cannot hold"))
        }
    }

    fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
        self.spend::<E>()?;
        Ok(Lite::Null)
    }

    fn visit_seq<A: SeqAccess<'a>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        self.spend::<A::Error>()?;
        let mut items = bumpalo::collections::Vec::new_in(self.0.arena);
        while let Some(v) = seq.next_element_seed(self.0)? {
            items.push(v);
        }
        Ok(Lite::Arr(items.into_bump_slice()))
    }

    fn visit_map<A: MapAccess<'a>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        self.spend::<A::Error>()?;
        let mut members = bumpalo::collections::Vec::new_in(self.0.arena);
        while let Some(k) = map.next_key_seed(self.0)? {
            let Lite::Str(k) = k else {
                return Err(A::Error::custom("a member name that is not a string"));
            };
            let v = map.next_value_seed(self.0)?;
            members.push((k, v));
        }
        Ok(Lite::Obj(members.into_bump_slice()))
    }
}

/// One value walked under a budget of values as [`LiteSeed`] reads it (the same grammar, the same
/// budget), and kept nowhere.
#[derive(Clone, Copy)]
struct Skim<'b>(&'b Cell<usize>);

impl<'de> DeserializeSeed<'de> for Skim<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Skim<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_str<E: Error>(self, _: &str) -> Result<(), E> {
        spend(self.0)
    }

    fn visit_bool<E: Error>(self, _: bool) -> Result<(), E> {
        spend(self.0)
    }

    fn visit_i64<E: Error>(self, _: i64) -> Result<(), E> {
        spend(self.0)
    }

    fn visit_u64<E: Error>(self, _: u64) -> Result<(), E> {
        spend(self.0)
    }

    fn visit_f64<E: Error>(self, v: f64) -> Result<(), E> {
        spend(self.0)?;
        if v.is_finite() {
            Ok(())
        } else {
            Err(E::custom("a number JSON cannot hold"))
        }
    }

    fn visit_unit<E: Error>(self) -> Result<(), E> {
        spend(self.0)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        spend(self.0)?;
        while seq.next_element_seed(self)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        spend(self.0)?;
        while map.next_key_seed(SkimText(self.0))?.is_some() {
            map.next_value_seed(self)?;
        }
        Ok(())
    }
}

/// A member name walked under a budget of values as [`LiteSeed`] reads one, and kept nowhere.
/// Anything but a string is refused.
#[derive(Clone, Copy)]
struct SkimText<'b>(&'b Cell<usize>);

impl<'de> DeserializeSeed<'de> for SkimText<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for SkimText<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }

    fn visit_str<E: Error>(self, _: &str) -> Result<(), E> {
        spend(self.0)
    }
}

/// One string read under a budget of values as [`LiteSeed`] reads a member name: borrowed from
/// the frame where it holds no escape; one that does is written into the reading thread's reused
/// head-text buffer. Anything but a string is refused.
#[derive(Clone, Copy)]
struct Text<'b>(&'b Cell<usize>);

impl<'de> DeserializeSeed<'de> for Text<'_> {
    type Value = Cow<'de, str>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Text<'_> {
    type Value = Cow<'de, str>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }

    fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<Self::Value, E> {
        spend(self.0)?;
        Ok(Cow::Borrowed(v))
    }

    fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
        spend(self.0)?;
        let mut text = HEAD_TEXT.with(Cell::take).unwrap_or_default();
        text.clear();
        text.push_str(v);
        Ok(Cow::Owned(text))
    }

    fn visit_string<E: Error>(self, v: String) -> Result<Self::Value, E> {
        spend(self.0)?;
        Ok(Cow::Owned(v))
    }
}

/// A head's `type` value, read under a budget of values as [`LiteSeed`] reads it: the string it
/// is, or `None` for any other value (walked and kept nowhere).
#[derive(Clone, Copy)]
struct TypeSeed<'b>(&'b Cell<usize>);

impl<'de> DeserializeSeed<'de> for TypeSeed<'_> {
    type Value = Option<Cow<'de, str>>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

/// Every value that is not a string is walked as [`Skim`] walks it, and is no `type`.
macro_rules! no_type {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            fn $name<E: Error>(self, $($arg: $ty),*) -> Result<Self::Value, E> {
                Skim(self.0).$name::<E>($($arg),*).map(|()| None)
            }
        )*
    };
}

impl<'de> Visitor<'de> for TypeSeed<'_> {
    type Value = Option<Cow<'de, str>>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<Self::Value, E> {
        Text(self.0).visit_borrowed_str(v).map(Some)
    }

    fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
        Text(self.0).visit_str(v).map(Some)
    }

    fn visit_string<E: Error>(self, v: String) -> Result<Self::Value, E> {
        Text(self.0).visit_string(v).map(Some)
    }

    no_type! {
        visit_bool(v: bool);
        visit_i64(v: i64);
        visit_u64(v: u64);
        visit_f64(v: f64);
        visit_unit();
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        Skim(self.0).visit_seq(seq).map(|()| None)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        Skim(self.0).visit_map(map).map(|()| None)
    }
}

/// A frame's head, read leniently: its `type` (the last one written, where that is a string) and
/// whether any top-level member is one of the names the read was asked after. What a far-end frame
/// says it is before anything reads what it carries; the member names are matched as they are
/// read, never kept, so a head is read without allocating.
#[derive(Debug, Default)]
pub struct Head<'a> {
    /// Whether a top-level member names one of the names the head was read for.
    pub named: bool,
    /// The `type` member, where the last one written is a string.
    pub ty: Option<Cow<'a, str>>,
}

impl Drop for Head<'_> {
    fn drop(&mut self) {
        recycle_head_text(self.ty.take());
    }
}

/// Return a head's escaped type buffer for the next read, including a repeated `type` member.
fn recycle_head_text(ty: Option<Cow<'_, str>>) {
    if let Some(Cow::Owned(text)) = ty {
        let _ = HEAD_TEXT.try_with(|slot| slot.set(Some(text)));
    }
}

impl<'a> Head<'a> {
    /// `frame`'s head, asked after no member name; `None` when it is not a JSON object.
    #[must_use]
    pub fn read(frame: &'a [u8]) -> Option<Self> {
        Self::read_naming(frame, &[])
    }

    /// `frame`'s head, [`Head::named`] answering whether a top-level member is one of `names`;
    /// `None` when it is not a JSON object.
    #[must_use]
    pub fn read_naming(frame: &'a [u8], names: &[&str]) -> Option<Self> {
        #[cfg(test)]
        crate::counts::bump(&crate::counts::HEAD_READS);
        head_of(
            frame,
            Named {
                names,
                count: 0,
                any: false,
            },
        )
        .map(|(keys, ty)| Head {
            named: keys.any,
            ty,
        })
    }
}

/// What a head read does with each top-level member name, in the order written.
pub(crate) trait HeadKeys<'a> {
    /// One more member name, borrowed from the frame.
    fn push(&mut self, key: Cow<'a, str>);
    /// One more member name the reader unescaped, lent for this call only.
    fn push_lent(&mut self, key: &str);
    /// How many member names were pushed.
    fn count(&self) -> usize;
}

/// The tests' reading of a head: every member name kept.
#[cfg(test)]
impl<'a> HeadKeys<'a> for Vec<Cow<'a, str>> {
    fn push(&mut self, key: Cow<'a, str>) {
        Vec::push(self, key);
    }
    fn push_lent(&mut self, key: &str) {
        Vec::push(self, Cow::Owned(key.to_owned()));
    }
    fn count(&self) -> usize {
        self.len()
    }
}

/// Member names counted, and matched against `names`, not kept.
struct Named<'n> {
    names: &'n [&'n str],
    count: usize,
    any: bool,
}

impl<'a> HeadKeys<'a> for Named<'_> {
    fn push(&mut self, key: Cow<'a, str>) {
        self.count += 1;
        self.any |= self.names.contains(&key.as_ref());
    }
    fn push_lent(&mut self, key: &str) {
        self.count += 1;
        self.any |= self.names.contains(&key);
    }
    fn count(&self) -> usize {
        self.count
    }
}

/// `frame`'s head, its member names handed to `keys`; `None` when it is not a JSON object.
pub(crate) fn head_of<'a, K: HeadKeys<'a>>(
    frame: &'a [u8],
    keys: K,
) -> Option<(K, Option<Cow<'a, str>>)> {
    let mut de = serde_json::Deserializer::from_slice(frame);
    let head = HeadVisitor(keys).deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some((head.keys, head.ty))
}

/// A head read whose member names go to `K`.
struct HeadOf<'a, K> {
    keys: K,
    ty: Option<Cow<'a, str>>,
}

impl<'de, K: HeadKeys<'de>> DeserializeSeed<'de> for HeadVisitor<K> {
    type Value = HeadOf<'de, K>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}

struct HeadVisitor<K>(K);

impl<'de, K: HeadKeys<'de>> Visitor<'de> for HeadVisitor<K> {
    type Value = HeadOf<'de, K>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut head = HeadOf {
            keys: self.0,
            ty: None,
        };
        while let Some(is_type) = map.next_key_seed(KeySeed {
            keys: &mut head.keys,
        })? {
            if is_type {
                recycle_head_text(head.ty.take());
                head.ty = map.next_value_seed(TypeSeed(&Cell::new(MAX_LITE_NODES)))?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(head)
    }
}

/// One member name of a head, handed to its [`HeadKeys`] as it is read (one the reader unescaped
/// only lent, never copied); answers whether it is `type`. A name past [`MAX_LITE_NODES`] of
/// them refuses the frame.
struct KeySeed<'k, K> {
    keys: &'k mut K,
}

impl<'de, K: HeadKeys<'de>> DeserializeSeed<'de> for KeySeed<'_, K> {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de, K: HeadKeys<'de>> Visitor<'de> for KeySeed<'_, K> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a member name")
    }

    fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<bool, E> {
        if self.keys.count() >= MAX_LITE_NODES {
            return Err(E::custom("too many frame members"));
        }
        self.keys.push(Cow::Borrowed(v));
        Ok(v == "type")
    }

    fn visit_str<E: Error>(self, v: &str) -> Result<bool, E> {
        if self.keys.count() >= MAX_LITE_NODES {
            return Err(E::custom("too many frame members"));
        }
        self.keys.push_lent(v);
        Ok(v == "type")
    }
}

/// The top-level member `key` of `frame`, the last one written (as [`Lite::get`] answers it), read
/// exactly as [`Lite::read_in`] reads the frame: `None` where that read fails (the same grammar,
/// the same budget of values), `Some(None)` where the frame names no such member or is not an
/// object. Only the member is kept, laid out in `arena`: every other value is walked and held
/// nowhere.
#[must_use]
pub fn member_in<'a>(frame: &'a [u8], key: &str, arena: &'a Bump) -> Option<Option<Lite<'a>>> {
    let budget = Cell::new(MAX_LITE_NODES);
    let mut de = serde_json::Deserializer::from_slice(frame);
    let member = MemberSeed {
        budget: &budget,
        key,
        arena,
    }
    .deserialize(&mut de)
    .ok()?;
    de.end().ok()?;
    Some(member)
}

/// [`member_in`] an arena of the read's own, kept for the test's life: the tests' reading.
#[cfg(test)]
#[must_use]
pub fn member<'a>(frame: &'a [u8], key: &str) -> Option<Option<Lite<'a>>> {
    member_in(frame, key, Box::leak(Box::new(Bump::new())))
}

/// One whole frame read under [`Lite::read_in`]'s budget, keeping only its top-level member `key`.
struct MemberSeed<'b, 'k, 'a> {
    budget: &'b Cell<usize>,
    key: &'k str,
    arena: &'a Bump,
}

impl<'a> DeserializeSeed<'a> for MemberSeed<'_, '_, 'a> {
    type Value = Option<Lite<'a>>;

    fn deserialize<D: Deserializer<'a>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

/// Every value that is not an object is walked as [`Skim`] walks it, and names no member.
macro_rules! not_an_object {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            fn $name<E: Error>(self, $($arg: $ty),*) -> Result<Self::Value, E> {
                Skim(self.budget).$name::<E>($($arg),*).map(|()| None)
            }
        )*
    };
}

impl<'a> Visitor<'a> for MemberSeed<'_, '_, 'a> {
    type Value = Option<Lite<'a>>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    not_an_object! {
        visit_str(v: &str);
        visit_bool(v: bool);
        visit_i64(v: i64);
        visit_u64(v: u64);
        visit_f64(v: f64);
        visit_unit();
    }

    fn visit_seq<A: SeqAccess<'a>>(self, seq: A) -> Result<Self::Value, A::Error> {
        Skim(self.budget).visit_seq(seq).map(|()| None)
    }

    fn visit_map<A: MapAccess<'a>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        spend::<A::Error>(self.budget)?;
        let seed = LiteSeed {
            budget: self.budget,
            arena: self.arena,
        };
        let mut kept = None;
        while let Some(is_key) = map.next_key_seed(NameIs {
            budget: self.budget,
            key: self.key,
        })? {
            if is_key {
                kept = Some(map.next_value_seed(seed)?);
            } else {
                map.next_value_seed(Skim(self.budget))?;
            }
        }
        Ok(kept)
    }
}

/// A member name read under a budget of values as [`LiteSeed`] reads one, answering whether it
/// is `key`, and kept nowhere. Anything but a string is refused.
#[derive(Clone, Copy)]
struct NameIs<'b, 'k> {
    budget: &'b Cell<usize>,
    key: &'k str,
}

impl<'de> DeserializeSeed<'de> for NameIs<'_, '_> {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for NameIs<'_, '_> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a member name")
    }

    fn visit_str<E: Error>(self, v: &str) -> Result<bool, E> {
        spend(self.budget)?;
        Ok(v == self.key)
    }
}

/// The length [`crate::media::base64_decode`] decodes `b64` to, counted without decoding or allocating the payload.
#[must_use]
pub fn base64_len(b64: &str) -> Option<usize> {
    #[cfg(test)]
    crate::counts::bump(&crate::counts::BASE64_LENS);
    digits_len(b64, b"+/")
}

/// [`base64_len`] over either base64 alphabet, the standard one (`+`, `/`) and the URL-safe one (`-`, `_`).
#[must_use]
pub fn base64_len_any_alphabet(b64: &str) -> Option<usize> {
    digits_len(b64, b"+/-_")
}

/// The decoded length of `b64` whose non-alphanumeric digits are `extra`.
fn digits_len(b64: &str, extra: &[u8]) -> Option<usize> {
    let mut digits = 0_usize;
    let mut padded = false;
    for &b in b64.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            padded = true;
            continue;
        }
        if padded || !(b.is_ascii_alphanumeric() || extra.contains(&b)) {
            return None;
        }
        digits += 1;
    }
    (digits % 4 != 1).then_some(digits / 4 * 3 + (digits % 4).saturating_sub(1))
}
