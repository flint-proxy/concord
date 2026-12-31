//! What the configs hold of a `.dat` file: each category they name, built and replaced on its own.

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use arc_swap::ArcSwap;
use concord_common::sync::lock;

use super::{GeoError, GeoFile};

pub(super) trait Category: Sized {
    const FILE: GeoFile;

    fn check(file: &mut (impl Read + Seek)) -> Result<(), GeoError>;

    fn read<R: Read + Seek>(
        spec: &str,
        file: &str,
        open: impl FnOnce() -> Result<R, GeoError>,
    ) -> Result<Self, GeoError>;

    fn heap_bytes(&self) -> usize;
}

pub struct Slot<C> {
    matcher: ArcSwap<C>,
}

impl<C> Slot<C> {
    pub(super) fn load(&self) -> arc_swap::Guard<Arc<C>> {
        self.matcher.load()
    }
}

type Registry<C> = HashMap<String, Weak<Slot<C>>>;

/// The configs hold the slots: a category is in use while one of them does.
pub(super) struct Slots<C>(Mutex<Registry<C>>);

impl<C> Default for Slots<C> {
    fn default() -> Self {
        Slots(Mutex::default())
    }
}

impl<C: Category> Slots<C> {
    pub(super) fn lock(&self) -> MutexGuard<'_, Registry<C>> {
        lock(&self.0)
    }

    pub(super) fn in_use(&self) -> bool {
        self.lock().values().any(|slot| slot.strong_count() > 0)
    }

    pub(super) fn memory(&self) -> Option<(usize, u64)> {
        // A publication holds this lock; the matchers outlast it.
        let matchers: Vec<_> = self
            .0
            .try_lock()
            .ok()?
            .values()
            .filter_map(Weak::upgrade)
            .map(|slot| slot.matcher.load_full())
            .collect();
        let bytes = matchers.iter().try_fold(0u64, |sum, matcher| {
            sum.checked_add(matcher.heap_bytes() as u64)
        })?;
        Some((matchers.len(), bytes))
    }

    pub(super) fn get<R: Read + Seek>(
        &self,
        spec: String,
        file: &str,
        open: impl FnOnce() -> Result<R, GeoError>,
    ) -> Result<Arc<Slot<C>>, GeoError> {
        let mut slots = self.lock();
        if let Some(slot) = slots.get(&spec).and_then(Weak::upgrade) {
            return Ok(slot);
        }
        let slot = Arc::new(Slot {
            matcher: ArcSwap::from_pointee(C::read(&spec, file, open)?),
        });
        slots.retain(|_, slot| slot.strong_count() > 0);
        slots.insert(spec, Arc::downgrade(&slot));
        Ok(slot)
    }

    /// The registry is free while categories are built, and held from the look that finds none
    /// first asked for meanwhile until they are published, so that none stays on the old file.
    pub(super) fn replace<R: Read + Seek, E>(
        &self,
        mut candidate: R,
        replace: impl FnOnce() -> Result<(), E>,
    ) -> Result<Result<(), E>, GeoError> {
        C::check(&mut candidate)?;
        let mut built = HashMap::new();
        loop {
            let slots = self.lock();
            let unbuilt = unbuilt(&slots, &built);
            if unbuilt.is_empty() {
                return Ok(replace().map(|()| publish(&slots, built)));
            }
            drop(slots);
            build(&mut candidate, unbuilt, &mut built)?;
        }
    }

    pub(super) fn reload<R: Read + Seek>(
        &self,
        open: impl FnOnce() -> Result<R, GeoError>,
    ) -> Result<(), GeoError> {
        // Opened under the registry: an install can replace the file until then.
        let slots = self.lock();
        let mut installed = open()?;
        C::check(&mut installed)?;
        let mut built = HashMap::new();
        build(&mut installed, unbuilt(&slots, &built), &mut built)?;
        publish(&slots, built);
        Ok(())
    }
}

fn unbuilt<C>(slots: &Registry<C>, built: &HashMap<String, C>) -> Vec<String> {
    slots
        .iter()
        .filter(|(spec, slot)| slot.strong_count() > 0 && !built.contains_key(*spec))
        .map(|(spec, _)| spec.clone())
        .collect()
}

fn build<C: Category, R: Read + Seek>(
    candidate: &mut R,
    specs: Vec<String>,
    built: &mut HashMap<String, C>,
) -> Result<(), GeoError> {
    for spec in specs {
        let candidate = &mut *candidate;
        let matcher = C::read(&spec, C::FILE.default_name(), move || {
            candidate
                .rewind()
                .map_err(|err| GeoError::Load(err.to_string()))?;
            Ok(candidate)
        })?;
        built.insert(spec, matcher);
    }
    Ok(())
}

fn publish<C>(slots: &Registry<C>, mut built: HashMap<String, C>) {
    for (spec, slot) in slots {
        if let Some(slot) = slot.upgrade()
            && let Some(matcher) = built.remove(spec)
        {
            slot.matcher.store(Arc::new(matcher));
        }
    }
}
