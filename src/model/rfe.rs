//! Restricted Function Exchange: partial reads, partial writes and deletes.
//!
//! SPINE lets a peer exchange a *subset* of a function's data instead of the whole
//! thing (Protocol Specification §5.3.4). A command carries [`Filter`](crate::model::Filter)s
//! that say which entries are addressed (*selectors*), which elements of them
//! (*elements*), and whether this is a partial update or a delete (`cmdControl`).
//!
//! The rules are short but easy to get wrong, and the SPINE implementation guide §3.3
//! devotes a table to the one that bites hardest:
//!
//! | `scaledNumber` sent | Full exchange | Partial exchange |
//! |---|---|---|
//! | `number` and `scale` | both apply | update both |
//! | `number` only | **invalid** | update `number`, keep the stored `scale` |
//! | `scale` only | **invalid** | keep the stored `number`, update `scale` |
//! | neither | **invalid** | unchanged |
//!
//! In other words, a partial update merges *into the stored value*, element by element,
//! all the way down — it does not replace it. Getting that wrong turns a 4.2 kW limit
//! into 42 MW the first time a peer sends a bare `number`.
//!
//! ```
//! use eebus::model::rfe::{self, Identified};
//! use eebus::model::{LoadControlLimitData, LoadControlLimitId, LoadControlLimitListData,
//!                    ScaledNumber, Number};
//!
//! let mut stored = LoadControlLimitListData {
//!     load_control_limit_data: Some(vec![LoadControlLimitData {
//!         limit_id: Some(LoadControlLimitId(1)),
//!         is_limit_active: Some(true),
//!         value: Some(ScaledNumber::new(42, 2)),          // 4200 W
//!         ..Default::default()
//!     }]),
//! };
//!
//! // A partial update that carries only the mantissa.
//! let update = LoadControlLimitListData {
//!     load_control_limit_data: Some(vec![LoadControlLimitData {
//!         limit_id: Some(LoadControlLimitId(1)),
//!         value: Some(ScaledNumber { number: Some(Number(30)), scale: None }),
//!         ..Default::default()
//!     }]),
//! };
//!
//! rfe::apply_partial(&mut stored, update);
//!
//! let entry = &stored.load_control_limit_data.as_ref().unwrap()[0];
//! assert_eq!(entry.value.as_ref().unwrap().to_f64(), Some(3000.0), "the scale was kept");
//! assert_eq!(entry.is_limit_active, Some(true), "untouched elements survive");
//! ```

use alloc::vec::Vec;

use crate::codec::Merge;

/// A list entry that can be told apart from its siblings.
pub trait Identified {
    /// The Rust names of the elements that identify an entry, in schema order.
    #[doc(hidden)]
    const IDENTIFIER_FIELDS: &'static [&'static str];

    /// True when the entry says which one it is.
    ///
    /// The use-case implementation guide §3.1 requires all primary and sub identifiers
    /// in every message, "regardless of being writeable or not". A sub identifier the
    /// Resource Specification gives a default — `valueType` of a measurement — may be
    /// absent, and then has that default.
    fn has_identity(&self) -> bool;

    /// True when the entry carries no identifier at all, not even a defaulted one.
    ///
    /// §5.3.4.3 gives such an entry a meaning of its own: it applies to every entry the
    /// command addresses.
    fn is_anonymous(&self) -> bool;

    /// True when `self` and `other` identify the same entry.
    fn same_entry(&self, other: &Self) -> bool;

    /// Copies the identifying elements from `from`.
    fn restore_identity(&mut self, from: &Self);
}

/// A SPINE `*ListData` function: a list of identified entries.
pub trait ListData {
    /// The type of one entry.
    type Item;

    /// The stored entries, if any.
    fn entries(&self) -> Option<&[Self::Item]>;

    /// The stored entries, for modification.
    fn entries_mut(&mut self) -> &mut Option<Vec<Self::Item>>;
}

/// An *elements* filter: which elements of an entry a command addresses.
pub trait Elements {
    /// The data type this filter addresses.
    type Target;

    /// Removes the addressed elements from `target`.
    fn clear_from(&self, target: &mut Self::Target);

    /// Removes everything *except* the addressed elements, which is what a partial
    /// *read* returns.
    fn retain_in(&self, target: &mut Self::Target);
}

/// A *selectors* filter: which entries of a list a command addresses.
///
/// Several of them in one filter select the entries that match *any* (§5.3.4.7.1), which
/// is why the functions below take a slice.
pub trait Selectors {
    /// The entry type this filter selects from.
    type Target;

    /// True when `target` satisfies every element the filter sets.
    ///
    /// Elements that cannot be matched by comparison are not considered, so a filter that
    /// [uses one](Self::uses_unsupported) must be refused before this is consulted.
    fn matches(&self, target: &Self::Target) -> bool;

    /// True when the filter sets an element that cannot be matched by comparison, such as
    /// an interval.
    ///
    /// The answer is SPINE `errorNumber` 8, "restricted function exchange combination
    /// not supported". Serving such a request as though the element were absent would
    /// return entries the peer explicitly excluded, which is worse than refusing.
    fn uses_unsupported(&self) -> bool;
}

/// A *selectors* filter of a function that is one value rather than a list: which parts of
/// the value a command addresses.
///
/// The schemas give each of these functions a selectors type of its own shape, so each
/// says for itself what its selectors do.
pub trait PartSelectors: Sized {
    /// The function's data type.
    type Target;

    /// Cuts `target` down to the parts any of `selectors` picks, for a partial read.
    fn retain(selectors: &[&Self], target: &mut Self::Target) -> Result<(), RestrictError>;

    /// Removes the parts any of `selectors` picks.
    fn remove(selectors: &[&Self], target: &mut Self::Target) -> Result<(), RestrictError> {
        let _ = (selectors, target);
        Err(RestrictError::Unsupported)
    }

    /// Rewrites `update` so that it names the parts of `stored` that `selectors` pick.
    fn address(
        selectors: &[&Self],
        stored: &Self::Target,
        update: &mut Self::Target,
    ) -> Result<(), RestrictError> {
        let _ = (selectors, stored, update);
        Err(RestrictError::Unsupported)
    }
}

/// The filter of a function the schemas give none: a type with no values.
#[derive(Clone, Copy, Debug)]
pub struct NoFilter<T>(core::convert::Infallible, core::marker::PhantomData<T>);

impl<T> Selectors for NoFilter<T> {
    type Target = T;

    fn matches(&self, _: &T) -> bool {
        match self.0 {}
    }

    fn uses_unsupported(&self) -> bool {
        match self.0 {}
    }
}

impl<T> Elements for NoFilter<T> {
    type Target = T;

    fn clear_from(&self, _: &mut T) {
        match self.0 {}
    }

    fn retain_in(&self, _: &mut T) {
        match self.0 {}
    }
}

impl<T> PartSelectors for NoFilter<T> {
    type Target = T;

    fn retain(_: &[&Self], _: &mut T) -> Result<(), RestrictError> {
        Ok(())
    }
}

/// Why a Restricted Function Exchange filter could not be applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RestrictError {
    /// The filter addresses a different function than the data it was applied to.
    #[error("the filter addresses a different function than the data")]
    Mismatch,
    /// The filter sets an element this implementation cannot match, such as an
    /// interval selector.
    #[error("the filter uses a selector that cannot be matched by comparison")]
    Unsupported,
    /// The update names no stored entry: its selectors match none, or its entries carry
    /// incomplete identifiers.
    #[error("the update does not say which stored entries it applies to")]
    Unaddressed,
}

impl RestrictError {
    /// The SPINE `errorNumber` this failure is reported with (§5.2.5.2).
    ///
    /// Number 8 where the *combination* is one this node does not support, number 7 where
    /// it is supported and this command does not fit the stored data.
    pub fn error_number(self) -> crate::model::ErrorNumber {
        match self {
            Self::Mismatch | Self::Unsupported => {
                crate::model::ErrorNumber::RestrictedExchangeNotSupported
            }
            Self::Unaddressed => crate::model::ErrorNumber::CommandRejected,
        }
    }
}

fn supported<S: Selectors>(selectors: &[&S]) -> Result<(), RestrictError> {
    if selectors.iter().any(|s| s.uses_unsupported()) {
        return Err(RestrictError::Unsupported);
    }
    Ok(())
}

/// Whether any of `selectors` picks `item`; none given picks everything.
fn selected<S: Selectors>(selectors: &[&S], item: &S::Target) -> bool {
    selectors.is_empty() || selectors.iter().any(|s| s.matches(item))
}

/// Answers a partial read of a list: the entries the selectors pick, cut down to the
/// elements the filter keeps.
///
/// Identifiers survive an `elements` filter whether or not it names them, which §5.3.4.5
/// requires: "identifiers of each list item in the reply SHALL be full".
pub fn restrict_list<L, S, E>(
    stored: &L,
    selectors: &[&S],
    elements: Option<&E>,
) -> Result<L, RestrictError>
where
    L: ListData + Default,
    L::Item: Identified + Clone,
    S: Selectors<Target = L::Item>,
    E: Elements<Target = L::Item>,
{
    supported(selectors)?;
    let cut_down = |item: &L::Item| {
        let mut entry = item.clone();
        if let Some(elements) = elements {
            elements.retain_in(&mut entry);
            entry.restore_identity(item);
        }
        entry
    };
    let mut out = L::default();
    *out.entries_mut() = stored.entries().map(|entries| {
        entries
            .iter()
            .filter(|item| selected(selectors, item))
            .map(cut_down)
            .collect()
    });
    Ok(out)
}

/// Answers a partial read of a function that is not a list.
pub fn restrict_value<T, S, E>(
    stored: &T,
    selectors: &[&S],
    elements: Option<&E>,
) -> Result<T, RestrictError>
where
    T: Clone,
    S: PartSelectors<Target = T>,
    E: Elements<Target = T>,
{
    let mut out = stored.clone();
    if !selectors.is_empty() {
        S::retain(selectors, &mut out)?;
    }
    if let Some(elements) = elements {
        elements.retain_in(&mut out);
    }
    Ok(out)
}

/// Rewrites a partial update so that every entry it carries names itself.
///
/// §5.3.4.2 lets an update say where it applies in three ways: by the identifiers in its
/// entries, by a selectors filter over an entry that carries none, or — with neither — by
/// meaning every stored entry. The last two come out as the first, one copy per entry they
/// address, so nothing downstream has to know which was used.
///
/// The specification forbids identifiers beside selectors; `TC_SPINE_RTS_004` sends both.
/// That is accepted where the two agree.
pub fn address_list<L, S>(stored: &L, update: &mut L, selectors: &[&S]) -> Result<(), RestrictError>
where
    L: ListData,
    L::Item: Identified + Clone,
    S: Selectors<Target = L::Item>,
{
    supported(selectors)?;
    let held = stored.entries().unwrap_or_default();
    let Some(items) = update.entries_mut() else {
        return Ok(());
    };
    if items.iter().all(Identified::has_identity) {
        let agrees = |item: &L::Item| {
            selected(selectors, item)
                || held
                    .iter()
                    .any(|entry| entry.same_entry(item) && selected(selectors, entry))
        };
        return match items.iter().all(agrees) {
            true => Ok(()),
            false => Err(RestrictError::Unaddressed),
        };
    }
    // §5.3.4.6 rule 3 has all entries identified or none, and an entry for everything
    // leaves nothing for a second one to say.
    let [everywhere] = items.as_slice() else {
        return Err(RestrictError::Unaddressed);
    };
    if !everywhere.is_anonymous() {
        return Err(RestrictError::Unaddressed);
    }
    let addressed: Vec<L::Item> = held
        .iter()
        .filter(|entry| entry.has_identity() && selected(selectors, entry))
        .map(|entry| {
            let mut item = everywhere.clone();
            item.restore_identity(entry);
            item
        })
        .collect();
    if addressed.is_empty() {
        return Err(RestrictError::Unaddressed);
    }
    *items = addressed;
    Ok(())
}

/// [`address_list`] for a function that is not a list.
pub fn address_value<S: PartSelectors>(
    stored: &S::Target,
    update: &mut S::Target,
    selectors: &[&S],
) -> Result<(), RestrictError> {
    if selectors.is_empty() {
        return Ok(());
    }
    S::address(selectors, stored, update)
}

/// Applies a full (non-partial) update: the list is replaced.
pub fn apply_full<L: ListData>(stored: &mut L, mut update: L) {
    *stored.entries_mut() = update.entries_mut().take();
}

/// Applies a partial update, merging each entry into the stored entry it identifies.
///
/// Entries whose identifiers match nothing stored are appended, which is how a peer
/// adds a list entry without resending the list.
pub fn apply_partial<L>(stored: &mut L, mut update: L)
where
    L: ListData,
    L::Item: Identified + Merge,
{
    let Some(incoming) = update.entries_mut().take() else {
        return;
    };
    let entries = stored.entries_mut().get_or_insert_with(Vec::new);

    for item in incoming {
        match entries.iter_mut().find(|e| e.same_entry(&item)) {
            Some(existing) => existing.merge(item),
            None => entries.push(item),
        }
    }
}

/// Applies one `cmdControl: delete` filter to a list.
///
/// The selectors say which entries, and without any the entries `update` identifies are
/// meant — all of them, where it identifies none. An elements filter removes those
/// elements *within* the addressed entries and leaves the entries standing, identifiers
/// included; without one the entries go.
///
/// LPC UC TS §3.4.1.4 withdraws a limit's `endTime` the first way: deleting the entry would
/// lift the curtailment rather than leave it open-ended.
pub fn delete_from_list<L, S, E>(
    stored: &mut L,
    update: &L,
    selectors: &[&S],
    elements: Option<&E>,
) -> Result<(), RestrictError>
where
    L: ListData,
    L::Item: Identified + Clone,
    S: Selectors<Target = L::Item>,
    E: Elements<Target = L::Item>,
{
    supported(selectors)?;
    let named = update.entries().unwrap_or_default();
    // Without a filter of either kind the payload is all there is to go by, and one that
    // names nothing deletes nothing.
    let nothing_named = named.is_empty() && elements.is_some();
    let addressed = |item: &L::Item| {
        if selectors.is_empty() {
            nothing_named || named.iter().any(|target| target.same_entry(item))
        } else {
            selected(selectors, item)
        }
    };
    let Some(entries) = stored.entries_mut() else {
        return Ok(());
    };
    match elements {
        None => entries.retain(|entry| !addressed(entry)),
        Some(elements) => {
            for entry in entries.iter_mut().filter(|entry| addressed(entry)) {
                let identity = entry.clone();
                elements.clear_from(entry);
                entry.restore_identity(&identity);
            }
        }
    }
    Ok(())
}

/// Applies one `cmdControl: delete` filter to a function that is not a list: the parts the
/// selectors pick go, or the elements the filter names, or — with neither — all of it.
pub fn delete_from_value<S, E>(
    stored: &mut S::Target,
    selectors: &[&S],
    elements: Option<&E>,
) -> Result<(), RestrictError>
where
    S: PartSelectors,
    S::Target: Default,
    E: Elements<Target = S::Target>,
{
    match (selectors, elements) {
        ([], None) => *stored = Default::default(),
        ([], Some(elements)) => elements.clear_from(stored),
        (_, None) => S::remove(selectors, stored)?,
        (_, Some(_)) => return Err(RestrictError::Unsupported),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        LoadControlLimitData, LoadControlLimitDataElements, LoadControlLimitId,
        LoadControlLimitListData, LoadControlLimitListDataSelectors, Number, ScaledNumber,
        TimePeriod, TimePeriodElements,
    };
    use alloc::vec;

    fn limit(id: u32, watts: i64) -> LoadControlLimitData {
        LoadControlLimitData {
            limit_id: Some(LoadControlLimitId(id)),
            is_limit_changeable: Some(true),
            is_limit_active: Some(true),
            value: Some(ScaledNumber::new(watts, 0)),
            ..Default::default()
        }
    }

    const NO_SELECTORS: &[&LoadControlLimitListDataSelectors] = &[];

    fn by_id(id: u32) -> LoadControlLimitListDataSelectors {
        LoadControlLimitListDataSelectors {
            limit_id: Some(LoadControlLimitId(id)),
        }
    }

    fn stored() -> LoadControlLimitListData {
        LoadControlLimitListData {
            load_control_limit_data: Some(vec![limit(1, 4200), limit(2, 11_000)]),
        }
    }

    /// A delete with neither filter removes what its payload names. Naming nothing, it
    /// removes nothing.
    #[test]
    fn a_delete_without_filters_goes_by_the_payload() {
        let none: Option<&LoadControlLimitDataElements> = None;
        let mut list = stored();
        let empty = LoadControlLimitListData::default();
        delete_from_list(&mut list, &empty, NO_SELECTORS, none).unwrap();
        assert_eq!(list, stored());

        // An elements filter clears its element in the entries named, and no other.
        let named = LoadControlLimitListData {
            load_control_limit_data: Some(vec![LoadControlLimitData {
                limit_id: Some(LoadControlLimitId(1)),
                ..Default::default()
            }]),
        };
        let value = LoadControlLimitDataElements {
            value: Some(Default::default()),
            ..Default::default()
        };
        delete_from_list(&mut list, &named, NO_SELECTORS, Some(&value)).unwrap();
        let entries = list.load_control_limit_data.unwrap();
        assert_eq!(entries[0].value, None);
        assert!(entries[1].value.is_some());
    }

    /// The implementation guide's merge table for `scaledNumber`.
    #[test]
    fn scaled_number_merge_table() {
        let cases: [(Option<i64>, Option<i16>, f64); 4] = [
            (Some(30), Some(1), 300.0), // both present: both update
            (Some(30), None, 3000.0),   // number only: the stored scale (2) is kept
            (None, Some(1), 420.0),     // scale only: the stored number (42) is kept
            (None, None, 4200.0),       // neither: unchanged
        ];

        for (number, scale, expected) in cases {
            let mut list = LoadControlLimitListData {
                load_control_limit_data: Some(vec![LoadControlLimitData {
                    limit_id: Some(LoadControlLimitId(1)),
                    value: Some(ScaledNumber::new(42, 2)), // 4200 W
                    ..Default::default()
                }]),
            };
            let update = LoadControlLimitListData {
                load_control_limit_data: Some(vec![LoadControlLimitData {
                    limit_id: Some(LoadControlLimitId(1)),
                    value: Some(ScaledNumber {
                        number: number.map(Number),
                        scale: scale.map(crate::model::Scale),
                    }),
                    ..Default::default()
                }]),
            };

            apply_partial(&mut list, update);

            let value = list.load_control_limit_data.as_ref().unwrap()[0]
                .value
                .as_ref()
                .unwrap();
            assert_eq!(
                value.to_f64(),
                Some(expected),
                "number={number:?} scale={scale:?}"
            );
        }
    }

    #[test]
    fn a_partial_update_leaves_untouched_elements_alone() {
        let mut list = stored();
        apply_partial(
            &mut list,
            LoadControlLimitListData {
                load_control_limit_data: Some(vec![LoadControlLimitData {
                    limit_id: Some(LoadControlLimitId(1)),
                    value: Some(ScaledNumber::new(2_000, 0)),
                    ..Default::default()
                }]),
            },
        );

        let entries = list.load_control_limit_data.as_ref().unwrap();
        assert_eq!(entries.len(), 2, "other entries are untouched");
        assert_eq!(entries[0].value.as_ref().unwrap().to_f64(), Some(2_000.0));
        assert_eq!(entries[0].is_limit_active, Some(true), "kept");
        assert_eq!(entries[1].value.as_ref().unwrap().to_f64(), Some(11_000.0));
    }

    #[test]
    fn an_unknown_entry_is_appended() {
        let mut list = stored();
        apply_partial(
            &mut list,
            LoadControlLimitListData {
                load_control_limit_data: Some(vec![limit(7, 500)]),
            },
        );
        assert_eq!(list.load_control_limit_data.as_ref().unwrap().len(), 3);
    }

    #[test]
    fn a_full_update_replaces_the_list() {
        let mut list = stored();
        apply_full(
            &mut list,
            LoadControlLimitListData {
                load_control_limit_data: Some(vec![limit(9, 1)]),
            },
        );
        let entries = list.load_control_limit_data.as_ref().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].limit_id, Some(LoadControlLimitId(9)));
    }

    #[test]
    fn deleting_an_entry_removes_only_that_entry() {
        let mut list = stored();
        delete_from_list(
            &mut list,
            &LoadControlLimitListData {
                load_control_limit_data: Some(vec![LoadControlLimitData {
                    limit_id: Some(LoadControlLimitId(1)),
                    ..Default::default()
                }]),
            },
            NO_SELECTORS,
            None::<&LoadControlLimitDataElements>,
        )
        .unwrap();
        let entries = list.load_control_limit_data.as_ref().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].limit_id, Some(LoadControlLimitId(2)));
    }

    /// LPC §3.4.1.4: withdraw a limit's `endTime` without disturbing anything else.
    #[test]
    fn deleting_a_nested_element_keeps_the_entry() {
        let mut list = LoadControlLimitListData {
            load_control_limit_data: Some(vec![LoadControlLimitData {
                limit_id: Some(LoadControlLimitId(1)),
                is_limit_active: Some(true),
                time_period: Some(TimePeriod {
                    start_time: Some("2026-08-30T10:00:00Z".into()),
                    end_time: Some("2026-08-30T11:00:00Z".into()),
                }),
                value: Some(ScaledNumber::new(4_200, 0)),
                ..Default::default()
            }]),
        };

        let elements = LoadControlLimitDataElements {
            time_period: Some(TimePeriodElements {
                end_time: Some(crate::codec::ElementTag),
                ..Default::default()
            }),
            ..Default::default()
        };
        delete_from_list(
            &mut list,
            &Default::default(),
            &[&by_id(1)],
            Some(&elements),
        )
        .unwrap();

        let entry = &list.load_control_limit_data.as_ref().unwrap()[0];
        let period = entry.time_period.as_ref().expect("the period survives");
        assert!(period.end_time.is_none(), "endTime is gone");
        assert!(period.start_time.is_some(), "startTime is not");
        assert_eq!(entry.value.as_ref().unwrap().to_f64(), Some(4_200.0));
    }

    /// An empty nested filter removes the whole structure.
    #[test]
    fn an_empty_nested_filter_removes_the_structure() {
        let mut list = LoadControlLimitListData {
            load_control_limit_data: Some(vec![LoadControlLimitData {
                limit_id: Some(LoadControlLimitId(1)),
                time_period: Some(TimePeriod {
                    start_time: Some("2026-08-30T10:00:00Z".into()),
                    end_time: Some("2026-08-30T11:00:00Z".into()),
                }),
                ..Default::default()
            }]),
        };
        let elements = LoadControlLimitDataElements {
            time_period: Some(TimePeriodElements::default()),
            ..Default::default()
        };
        delete_from_list(
            &mut list,
            &Default::default(),
            NO_SELECTORS,
            Some(&elements),
        )
        .unwrap();
        assert!(
            list.load_control_limit_data.as_ref().unwrap()[0]
                .time_period
                .is_none()
        );
    }

    /// Several selectors are a logical OR (§5.3.4.7.1), and an empty one constrains nothing.
    #[test]
    fn selectors_pick_out_matching_entries() {
        let mut list = stored();
        list.load_control_limit_data
            .as_mut()
            .unwrap()
            .push(limit(3, 1));
        let picked = |selectors: &[&LoadControlLimitListDataSelectors]| {
            restrict_list(&list, selectors, None::<&LoadControlLimitDataElements>)
                .expect("a matchable selector")
                .load_control_limit_data
                .expect("entries")
                .iter()
                .map(|e| e.limit_id.unwrap().get())
                .collect::<Vec<_>>()
        };
        assert_eq!(picked(&[&by_id(2)]), [2]);
        assert_eq!(picked(&[&by_id(3), &by_id(1)]), [1, 3]);
        assert_eq!(picked(&[&Default::default()]), [1, 2, 3]);
    }

    /// §5.3.4.2 and §5.3.4.3: an update may name its entries, select them, or mean all.
    #[test]
    fn an_update_is_addressed_by_identifier_by_selector_or_everywhere() {
        let list = |items| LoadControlLimitListData {
            load_control_limit_data: Some(items),
        };
        let anonymous = || LoadControlLimitData {
            is_limit_active: Some(false),
            ..Default::default()
        };
        let addressed = |items, selectors: &[&LoadControlLimitListDataSelectors]| {
            let mut update = list(items);
            address_list(&stored(), &mut update, selectors).map(|()| {
                let items = update.load_control_limit_data.unwrap();
                items
                    .iter()
                    .map(|e| e.limit_id.unwrap().get())
                    .collect::<Vec<_>>()
            })
        };

        assert_eq!(addressed(vec![anonymous()], &[&by_id(2)]), Ok(vec![2]));
        assert_eq!(addressed(vec![anonymous()], &[]), Ok(vec![1, 2]));
        assert_eq!(addressed(vec![limit(1, 5)], &[]), Ok(vec![1]));
        assert_eq!(addressed(vec![limit(1, 5)], &[&by_id(1)]), Ok(vec![1]));

        let refused = Err(RestrictError::Unaddressed);
        assert_eq!(addressed(vec![anonymous()], &[&by_id(9)]), refused);
        assert_eq!(addressed(vec![limit(1, 5)], &[&by_id(2)]), refused);
        assert_eq!(addressed(vec![anonymous(), limit(1, 5)], &[]), refused);
        assert_eq!(addressed(vec![anonymous(), anonymous()], &[]), refused);
    }

    /// SPINE §5.3.4.3: a delete carries the same filters a read does.
    ///
    /// The selectors say which entries; the elements say which parts of them. LPC UC TS
    /// §3.4.1.4 uses the second to withdraw a limit's `endTime` — removing the whole
    /// entry instead lifts the curtailment rather than shortening it.
    #[test]
    fn a_delete_filter_addresses_entries_and_elements_separately() {
        let elements = LoadControlLimitDataElements {
            time_period: Some(TimePeriodElements {
                end_time: Some(crate::codec::ElementTag),
                ..Default::default()
            }),
            ..Default::default()
        };
        let only_two = LoadControlLimitListDataSelectors {
            limit_id: Some(LoadControlLimitId(2)),
        };

        let mut list = stored();
        for entry in list.load_control_limit_data.as_mut().unwrap() {
            entry.time_period = Some(TimePeriod {
                start_time: Some("2026-08-30T10:00:00Z".into()),
                end_time: Some("2026-08-30T11:00:00Z".into()),
            });
        }

        // Selectors alone: the entry goes.
        let mut entries_only = list.clone();
        delete_from_list(
            &mut entries_only,
            &Default::default(),
            &[&only_two],
            None::<&LoadControlLimitDataElements>,
        )
        .unwrap();
        let kept = entries_only.load_control_limit_data.expect("entries");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].limit_id, Some(LoadControlLimitId(1)));

        // Selectors and elements: the entry stays and the element goes, from that entry
        // and no other.
        delete_from_list(
            &mut list,
            &Default::default(),
            &[&only_two],
            Some(&elements),
        )
        .unwrap();
        let kept = list.load_control_limit_data.expect("entries");
        assert_eq!(kept.len(), 2, "no entry was removed");
        let two = kept
            .iter()
            .find(|e| e.limit_id == Some(LoadControlLimitId(2)))
            .expect("the addressed entry");
        assert!(two.time_period.as_ref().unwrap().end_time.is_none());
        assert!(two.time_period.as_ref().unwrap().start_time.is_some());
        assert_eq!(two.limit_id, Some(LoadControlLimitId(2)), "identity kept");
        let one = kept
            .iter()
            .find(|e| e.limit_id == Some(LoadControlLimitId(1)))
            .expect("the untouched entry");
        assert!(one.time_period.as_ref().unwrap().end_time.is_some());
    }

    #[test]
    fn identifiers_are_the_leading_id_elements() {
        assert_eq!(LoadControlLimitData::IDENTIFIER_FIELDS, ["limit_id"]);
        assert!(limit(1, 1).same_entry(&limit(1, 999)));
        assert!(!limit(1, 1).same_entry(&limit(2, 1)));
        assert!(
            !LoadControlLimitData::default().same_entry(&LoadControlLimitData::default()),
            "an entry without identifiers matches nothing"
        );
    }
}
