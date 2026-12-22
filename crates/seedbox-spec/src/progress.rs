//! Application progress budget shared by authoring, retained inputs and PV launch.

use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

/// Translated application blocks between progress charges. Zero is invalid on every wire boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProgressBudget(NonZeroU32);

impl ProgressBudget {
    /// Small standalone Machine default; service projects use [`Default`].
    pub const MACHINE_DEFAULT: Self = Self(NonZeroU32::new(32).expect("nonzero budget"));

    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl Default for ProgressBudget {
    fn default() -> Self {
        Self(NonZeroU32::new(10_000).expect("nonzero budget"))
    }
}

impl From<NonZeroU32> for ProgressBudget {
    fn from(value: NonZeroU32) -> Self {
        Self(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_have_one_numeric_wire_format() {
        for value in [1, 32, 10_000, u32::MAX] {
            let budget: ProgressBudget = serde_json::from_value(value.into()).unwrap();
            assert_eq!(budget.get(), value);
            assert_eq!(serde_json::to_value(budget).unwrap(), value);
        }
        assert!(serde_json::from_value::<ProgressBudget>(0.into()).is_err());
        assert_eq!(ProgressBudget::default().get(), 10_000);
        assert_eq!(ProgressBudget::MACHINE_DEFAULT.get(), 32);
    }
}
