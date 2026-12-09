// Copyright 2020 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Virtual machine guest memory abstraction.

pub mod dirty_log;
mod guest_address;
pub mod guest_memory;
pub mod udmabuf;
mod udmabuf_bindings;

pub use guest_address::*;
pub use guest_memory::Error as GuestMemoryError;
pub use guest_memory::*;

pub use crate::dirty_log::DirtyBitmap;
pub use crate::dirty_log::DirtyLog;
pub use crate::dirty_log::DirtyLogError;
pub use crate::dirty_log::PagemapDirtyTracker;
pub use crate::dirty_log::PagemapError;
pub use crate::dirty_log::DIRTY_LOG_PAGE_SIZE;
