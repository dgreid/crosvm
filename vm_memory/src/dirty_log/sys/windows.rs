// Copyright 2026 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::io;
use std::ops::Range;

use crate::dirty_log::PagemapError;
use crate::GuestMemory;

pub(crate) fn synchronize_workers() -> io::Result<()> {
    Ok(())
}

/// Stub `PagemapDirtyTracker` on Windows (not supported).
#[derive(Debug)]
pub struct PagemapDirtyTracker;

impl PagemapDirtyTracker {
    pub fn new(_mem: &GuestMemory) -> Result<Self, PagemapError> {
        Err(PagemapError::Unsupported)
    }

    pub fn harvest_and_rearm(&self) -> io::Result<Vec<Range<u64>>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "PagemapDirtyTracker is not supported on Windows",
        ))
    }
}
