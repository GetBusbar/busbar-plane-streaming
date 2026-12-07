// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The `streaming` plane as a droppable `kind: plane` plugin: the logic crate exposes only its
//! `PLUGIN` header, exported here as this image's ONE symbol, `busbar_plugin` (`export!`, whose one
//! `#[unsafe(no_mangle)]` is written inside the SDK's macro and does not count against this crate, which
//! forbids `unsafe_code`). The logic crate holds no `unsafe` and exports nothing, so a build that links it
//! carries no symbol.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]
#![deny(missing_docs)]

busbar_plugin_sdk::export!(busbar_plane_streams::PLUGIN);
