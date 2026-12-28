use serde::{Deserialize, Serialize};

// ==================== Signal Types ====================

/// Nanonis signal index (0-127) for TCP protocol
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SignalIndex(pub u8);

impl SignalIndex {
    pub fn new(index: u8) -> Self {
        Self(index)
    }

    pub fn get(&self) -> u8 {
        self.0
    }
}

impl From<SignalIndex> for u8 {
    fn from(signal: SignalIndex) -> Self {
        signal.0
    }
}

impl From<SignalIndex> for i32 {
    fn from(signal: SignalIndex) -> Self {
        signal.0 as i32
    }
}

impl TryFrom<usize> for SignalIndex {
    type Error = crate::error::NanonisError;

    /// Fails for an index beyond [`MAX_SIGNAL_INDEX`](crate::MAX_SIGNAL_INDEX).
    fn try_from(index: usize) -> Result<Self, Self::Error> {
        match u8::try_from(index) {
            Ok(index) if index <= crate::MAX_SIGNAL_INDEX => Ok(Self(index)),
            _ => Err(crate::error::NanonisError::Protocol(format!(
                "Signal index {index} out of range (0-{})",
                crate::MAX_SIGNAL_INDEX
            ))),
        }
    }
}

impl From<u8> for SignalIndex {
    fn from(index: u8) -> Self {
        Self(index)
    }
}

#[derive(Debug, Clone)]
pub struct SignalFrame {
    pub counter: u64,
    pub data: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_index_from_usize_checks_the_range() {
        assert_eq!(SignalIndex::try_from(127usize).unwrap(), SignalIndex(127));
        assert!(SignalIndex::try_from(128usize).is_err());
        // 300 would wrap to 44 as a `u8`.
        assert!(SignalIndex::try_from(300usize).is_err());
    }
}
