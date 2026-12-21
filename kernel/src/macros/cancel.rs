//! The one place where the macro system depends on `programs::Cancellation`.
//!
//! Every other module of the macro system talks to a cancellation token
//! through the [`Cancel`] trait and the [`Token`] alias defined here. If
//! `programs.rs` changes its token type, its visibility or the semantics of
//! its parent chain, this file is the only one that has to follow, and the
//! macro tests fail loudly instead of losing a cancellation silently.

use std::fmt::Debug;

use crate::programs::Cancellation;

/// The cancellation token the macro system uses.
pub type Token = Cancellation;

/// What the macro system needs from a cancellation token.
pub trait Cancel: Clone + Debug {
    /// A fresh token nobody has cancelled.
    fn fresh() -> Self;

    /// A token that is cancelled as soon as any parent is.
    fn linked(parents: Vec<Self>) -> Self;

    /// Cancel this token. Every token linked under it is cancelled too.
    fn cancel(&self);

    /// Whether this token, or any token it was linked under, is cancelled.
    fn cancelled(&self) -> bool;
}

impl Cancel for Cancellation {
    fn fresh() -> Self {
        Self::default()
    }

    fn linked(parents: Vec<Self>) -> Self {
        Cancellation::linked(parents.into_iter())
    }

    fn cancel(&self) {
        Cancellation::cancel(self);
    }

    fn cancelled(&self) -> bool {
        Cancellation::cancelled(self)
    }
}
