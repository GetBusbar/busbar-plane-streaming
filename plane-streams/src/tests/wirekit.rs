// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! What the tests write and read records with: the plane sink over a staged answer or a fixed block, and the
//! writer methods on a staged answer. Tests may name the wire; the plugin's source does not.

use busbar_plugin_sdk::records::{Fixed, Full, Pod, Writer};
use busbar_plugin_sdk::typed::plane::{Sink, Staged};

/// A staged answer read back as the records a plane wrote.
pub(crate) type Reply = Staged;

/// The records writer's methods, on a staged answer.
pub(crate) trait Put {
    fn put(&mut self, tag: u16, body: &[u8]) -> Result<(), Full>;
    fn put_pod<T: Pod>(&mut self, tag: u16, v: &T) -> Result<(), Full>;
    fn put_pod_tail<T: Pod>(&mut self, tag: u16, v: &T, tail: &[u8]) -> Result<(), Full>;
    fn put_text(&mut self, tag: u16, text: &str) -> Result<(), Full>;
    fn put_pair(&mut self, tag: u16, name: &str, value: &[u8]) -> Result<(), Full>;
    fn put_ledger(&mut self, thing: &str, total_micros: u64) -> Result<(), Full>;
}

impl Put for Staged {
    fn put(&mut self, tag: u16, body: &[u8]) -> Result<(), Full> {
        self.w().put(tag, body)
    }
    fn put_pod<T: Pod>(&mut self, tag: u16, v: &T) -> Result<(), Full> {
        self.w().put_pod(tag, v)
    }
    fn put_pod_tail<T: Pod>(&mut self, tag: u16, v: &T, tail: &[u8]) -> Result<(), Full> {
        self.w().put_pod_tail(tag, v, tail)
    }
    fn put_text(&mut self, tag: u16, text: &str) -> Result<(), Full> {
        self.w().put_text(tag, text)
    }
    fn put_pair(&mut self, tag: u16, name: &str, value: &[u8]) -> Result<(), Full> {
        self.w().put_pair(tag, name, value)
    }
    fn put_ledger(&mut self, thing: &str, total_micros: u64) -> Result<(), Full> {
        self.w().put_ledger(thing, total_micros)
    }
}

/// A fixed block as a plane sink.
pub(crate) struct Block<'a>(pub(crate) Fixed<'a>);

impl<'a> Sink for Block<'a> {
    type W = Fixed<'a>;
    fn w(&mut self) -> &mut Fixed<'a> {
        &mut self.0
    }
}
