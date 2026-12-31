// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An error whose text is written for the person who asked.
//!
//! Most errors are the platform's own, and their text is for its log. Where
//! an error says what its reader can change, it is made a [`ForPeople`], so
//! that an answer built far from it can tell the two apart.

/// A sentence that says what its reader can change, and names nothing of the
/// platform's own.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ForPeople(pub String);
