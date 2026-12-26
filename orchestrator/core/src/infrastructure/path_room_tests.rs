// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How much room a mount's paths take, alone and beside other mounts.

use super::{weight, Limits, NoRoom, Room, SharedRoom};

const LIMITS: Limits = Limits {
    one: 100,
    sure: 20,
    shared: 100,
};

#[test]
fn a_mount_grows_to_its_own_limit() {
    let mut room = Room::new(SharedRoom::new(LIMITS));
    assert_eq!(room.grow(100), Ok(()));
    assert_eq!(room.grow(1), Err(NoRoom));
    room.shrink(1);
    assert_eq!(room.grow(1), Ok(()));
}

/// What one mount took is not another's, but a small mount always fits.
#[test]
fn a_mount_always_has_its_sure_part() {
    let shared = SharedRoom::new(LIMITS);
    let mut first = Room::new(shared.clone());
    let mut second = Room::new(shared.clone());
    first.grow(100).unwrap();
    // The first took 80 of the shared 100, so 20 are left beside the 20 sure.
    assert_eq!(second.grow(41), Err(NoRoom));
    assert_eq!(second.grow(40), Ok(()));
    let mut third = Room::new(shared);
    assert_eq!(third.grow(20), Ok(()));
    assert_eq!(third.grow(1), Err(NoRoom));
    // A mount that ends gives everything back.
    drop(first);
    assert_eq!(third.grow(80), Ok(()));
}

/// What had to be taken past a limit is counted, and given back like the rest.
#[test]
fn room_taken_anyway_is_given_back() {
    let shared = SharedRoom::new(LIMITS);
    let mut room = Room::new(shared.clone());
    room.grow_anyway(150);
    assert_eq!(room.grow(1), Err(NoRoom));
    room.shrink(150);
    let mut other = Room::new(shared);
    assert_eq!(other.grow(100), Ok(()));
}

#[test]
fn a_long_path_weighs_more() {
    assert_eq!(weight(&"x".repeat(4000)) - weight(""), 4000);
}
