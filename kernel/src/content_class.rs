//! Content categories shared by the standalone Harness and SQLite archive.
use serde::{Deserialize, Serialize};

/// Bit mask of semantic categories. Authorization is independent of Ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContentClass(pub u16);
impl ContentClass {
    pub const NONE: Self = Self(0);
    pub const SECURITY: Self = Self(1);
    pub const PRIVACY: Self = Self(2);
    pub const HEALTH: Self = Self(4);
    /// Every known category. The trusted host bypasses class filtering; this
    /// is its reported mask as well as a convenient complete grant.
    pub const ALL: Self = Self(u16::MAX);
    pub fn bits(self) -> u16 {
        self.0
    }
    pub fn from_bits(bits: u16) -> Self {
        Self(bits)
    }
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    /// The configuration spelling: `security`, `privacy` or `health`.
    pub fn parse_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "security" => Some(Self::SECURITY),
            "privacy" => Some(Self::PRIVACY),
            "health" => Some(Self::HEALTH),
            _ => None,
        }
    }
    pub fn names(self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.contains(Self::SECURITY) { names.push("security"); }
        if self.contains(Self::PRIVACY) { names.push("privacy"); }
        if self.contains(Self::HEALTH) { names.push("health"); }
        names
    }
}
impl std::ops::BitOr for ContentClass {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self { Self(self.0 | rhs.0) }
}
impl std::ops::BitAnd for ContentClass {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self { Self(self.0 & rhs.0) }
}
impl std::ops::Not for ContentClass {
    type Output = Self;
    fn not(self) -> Self { Self(!self.0) }
}
