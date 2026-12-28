//! What one data-carrying command does to the data it addresses.
//!
//! A peer's write to this device and a peer's notification to it are the same operation
//! (Protocol Specification §5.3.4.3 says so), so both go through here: read the filters,
//! work out which stored entries they address, and compute the state that results. Nothing
//! is changed in place — a command that cannot be applied completely is not applied at all
//! (§5.3.4.2).

use alloc::vec::Vec;

use crate::model::rfe::RestrictError;
use crate::model::{Cmd, CmdData, Filter, FilterSelectors};

/// The filters of one command.
///
/// A command may carry a delete *and* a partial update, and LPC UC TS §3.4.1.4 is built on
/// it: one filter deletes a limit's `endTime`, the next writes the new value, so a
/// Controllable System never observes the limit without one or the other.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Exchange {
    /// The delete filters, in the order the command gives them.
    pub(super) deletes: Vec<Filter>,
    /// Whether a filter asked for a partial update.
    pub(super) partial: bool,
    /// The selectors that say which entries the partial update applies to.
    selectors: Vec<FilterSelectors>,
}

impl Exchange {
    pub(super) fn of(cmd: &Cmd) -> Self {
        let filters = || cmd.filter.iter().flatten();
        Self {
            deletes: filters().filter(|f| f.is_delete()).cloned().collect(),
            partial: cmd.is_partial(),
            selectors: filters()
                .filter(|f| f.is_partial())
                .flat_map(|f| f.selectors.iter().flatten().cloned())
                .collect(),
        }
    }

    /// Whether this is a restricted exchange rather than a whole function.
    pub(super) fn is_restricted(&self) -> bool {
        self.partial || !self.deletes.is_empty()
    }

    /// Whether any filter addresses by selectors.
    pub(super) fn has_selectors(&self) -> bool {
        !self.selectors.is_empty()
            || self
                .deletes
                .iter()
                .any(|f| f.selectors.as_ref().is_some_and(|s| !s.is_empty()))
    }

    /// Whether the payload's own identifiers are what says which entries are meant.
    ///
    /// They are not where a selector says so instead, for the partial update or for every
    /// delete of a command that stores nothing.
    pub(super) fn addresses_by_identifier(&self) -> bool {
        if self.partial {
            return self.selectors.is_empty();
        }
        let unselected = |f: &Filter| f.selectors.as_ref().is_none_or(Vec::is_empty);
        self.deletes.is_empty() || self.deletes.iter().any(unselected)
    }

    /// Rewrites `update` so that every entry of it names the stored entry it applies to.
    ///
    /// Resolved against the data as it stands before the command, so a delete in the same
    /// command cannot take away what its partial update selects.
    pub(super) fn address(
        &self,
        stored: Option<&CmdData>,
        update: &mut CmdData,
    ) -> Result<(), RestrictError> {
        if !self.partial {
            return Ok(());
        }
        match stored {
            Some(stored) => update.address(stored, &self.selectors),
            None => {
                let empty = CmdData::empty(update.key()).ok_or(RestrictError::Unsupported)?;
                update.address(&empty, &self.selectors)
            }
        }
    }

    /// The state this command turns `stored` into.
    pub(super) fn resolve(
        &self,
        stored: Option<&CmdData>,
        update: &CmdData,
    ) -> Result<CmdData, RestrictError> {
        if !self.is_restricted() {
            return Ok(update.clone());
        }
        let mut resolved = match stored {
            Some(stored) => stored.clone(),
            None => CmdData::empty(update.key()).ok_or(RestrictError::Unsupported)?,
        };
        for filter in &self.deletes {
            resolved.delete_restricted(
                update,
                filter.selectors.as_deref().unwrap_or_default(),
                filter.elements.as_ref(),
            )?;
        }
        if self.partial {
            resolved.apply(update.clone(), true)?;
        }
        Ok(resolved)
    }
}
