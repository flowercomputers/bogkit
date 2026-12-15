//! Which tables are served from mappings, and which through the block
//! cache.
//!
//! A mapped table is read with no copy and no cache, which is several
//! times the faster while its pages are in memory and worse than the
//! cache once they are not: the kernel then evicts by its own lights,
//! knowing nothing of blocks. So tables are mapped only while they fit
//! in [`map_size`](StoreOptions::map_size), the most read for their size
//! first, and the rest go through the cache. The choice is made again
//! whenever the set of tables changes, and every [`REPLAN_EVERY`] while
//! there is a choice to make.
//!
//! Nothing flips at the line: a mapped table stays mapped while the plan
//! is within the budget, a cached one is only mapped while the plan is
//! within [`PROMOTE_BELOW`] of it, and a mapped table is ranked as if it
//! were read [`INCUMBENT`] times as much as it is.

use std::time::{Duration, Instant};

use super::{Shared, PoisonError, Arc, Table, Relaxed, TableStats};

/// How often the plan is remade while some table is not mapped.
pub(super) const REPLAN_EVERY: Duration = Duration::from_secs(10);
/// A table's reads count for half as much this long after they are made.
const HALF_LIFE: f64 = 60.0;
/// A cached table is mapped only if that leaves the plan within this
/// share of the budget, as (numerator, denominator).
const PROMOTE_BELOW: (u64, u64) = (4, 5);
/// How much hotter than a mapped table a cached one must be to rank
/// above it.
const INCUMBENT: f64 = 2.0;

/// What the planner keeps between plans.
pub(super) struct Tiers {
    /// When reads were last folded into the tables' heat.
    folded: Instant,
}

impl Default for Tiers {
    fn default() -> Self {
        Tiers {
            folded: Instant::now(),
        }
    }
}

/// One table as the plan sees it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Candidate {
    pub(super) number: u64,
    pub(super) size: u64,
    pub(super) heat: f64,
    pub(super) mapped: bool,
}

/// Whether each of `tables` should be mapped, given `budget` bytes of
/// mappings.
pub(super) fn plan(tables: &[Candidate], budget: u64) -> Vec<bool> {
    let rank = |t: &Candidate| {
        let per_byte = t.heat / t.size.max(1) as f64;
        per_byte * if t.mapped { INCUMBENT } else { 1.0 }
    };
    let mut order: Vec<usize> = (0..tables.len()).collect();
    // most read for its size first; with nothing to tell them apart,
    // what is mapped already, then the smallest, then the newest
    order.sort_by(|&a, &b| {
        let (a, b) = (&tables[a], &tables[b]);
        rank(b)
            .total_cmp(&rank(a))
            .then(b.mapped.cmp(&a.mapped))
            .then(a.size.cmp(&b.size))
            .then(b.number.cmp(&a.number))
    });
    let promote = budget / PROMOTE_BELOW.1 * PROMOTE_BELOW.0;
    let mut used = 0u64;
    let mut out = vec![false; tables.len()];
    for i in order {
        let t = &tables[i];
        let limit = if t.mapped { budget } else { promote };
        // a table with nothing a mapping can serve stays with the cache
        if t.size > 0 && used.saturating_add(t.size) <= limit {
            used += t.size;
            out[i] = true;
        }
    }
    out
}

impl Shared {
    /// Remake the plan and apply it. Cheap: it reads a few numbers per
    /// table. A table that cannot be mapped is left to the cache.
    pub fn plan_tiers(&self) {
        let mut tiers = self.tiers.lock().unwrap_or_else(PoisonError::into_inner);
        let version = self.current.load();
        let decay = 0.5f64.powf(tiers.folded.elapsed().as_secs_f64() / HALF_LIFE);
        tiers.folded = Instant::now();
        let candidates: Vec<Candidate> = version
            .tables
            .iter()
            .map(|t| {
                let heat = t.heat() * decay + t.take_reads() as f64;
                t.set_heat(heat);
                Candidate {
                    number: t.number(),
                    size: t.plain_bytes(),
                    heat,
                    mapped: t.is_mapped(),
                }
            })
            .collect();
        let mapped = plan(&candidates, self.opts.map_size as u64);
        for (table, &map) in version.tables.iter().zip(&mapped) {
            if map == table.is_mapped() {
                continue;
            }
            if table.set_mapped(map).is_ok() && map {
                // its blocks are no use to the cache now
                self.cache.forget_blocks(table.number());
            }
        }
        // with every table mapped that can be, there is nothing to choose
        // between until the tables change, which plans again
        let settled = |t: &Arc<Table>| t.is_mapped() || t.plain_bytes() == 0;
        let again = match version.tables.iter().all(settled) {
            true => u64::MAX,
            false => (self.opened.elapsed() + REPLAN_EVERY).as_millis() as u64,
        };
        self.replan_at.store(again, Relaxed);
    }

    /// Ask the maintenance thread for a new plan if one is due. Called
    /// where reads begin, so a store that is only read still follows
    /// what is read.
    #[inline]
    pub(super) fn replan_if_due(&self) {
        let at = self.replan_at.load(Relaxed);
        if at != u64::MAX
            && self.opened.elapsed().as_millis() as u64 >= at
            // one request a period, whoever notices first
            && self
                .replan_at
                .compare_exchange(at, u64::MAX, Relaxed, Relaxed)
                .is_ok()
        {
            self.request_maintenance();
        }
    }

    /// Each table: its size, whether it is mapped, and how much it has
    /// been read lately. Oldest first.
    pub fn table_stats(&self) -> Vec<TableStats> {
        let version = self.current.load();
        version
            .tables
            .iter()
            .map(|t| TableStats {
                number: t.number(),
                epoch: t.epoch(),
                bytes: t.size(),
                plain_bytes: t.plain_bytes(),
                mapped: t.is_mapped(),
                heat: t.heat() + t.peek_reads() as f64,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(number: u64, size: u64, heat: f64, mapped: bool) -> Candidate {
        Candidate {
            number,
            size,
            heat,
            mapped,
        }
    }

    #[test]
    fn unread_tables_are_mapped_smallest_first_while_they_fit() {
        let tables = [
            table(1, 700, 0.0, false),
            table(2, 200, 0.0, false),
            table(3, 100, 0.0, false),
        ];
        assert_eq!(plan(&tables, 0), [false, false, false]);
        assert_eq!(plan(&tables, 400), [false, true, true]);
        assert_eq!(plan(&tables, u64::MAX), [true, true, true]);
    }

    #[test]
    fn the_most_read_for_its_size_is_mapped_first() {
        // the large one is read most, but the small one more per byte
        let tables = [table(1, 600, 600.0, false), table(2, 100, 300.0, false)];
        assert_eq!(plan(&tables, 800), [false, true]);
        assert_eq!(plan(&tables, 1000), [true, true]);
    }

    #[test]
    fn nothing_flips_at_the_line() {
        // room to keep a mapped table is not room to map one
        assert_eq!(plan(&[table(1, 900, 1.0, true)], 1000), [true]);
        assert_eq!(plan(&[table(1, 900, 1.0, false)], 1000), [false]);
        assert_eq!(plan(&[table(1, 800, 1.0, false)], 1000), [true]);
        // over the budget, it goes
        assert_eq!(plan(&[table(1, 1100, 1.0, true)], 1000), [false]);

        // a little hotter does not displace what is mapped; twice does
        let warm = [table(1, 500, 100.0, true), table(2, 500, 150.0, false)];
        assert_eq!(plan(&warm, 600), [true, false]);
        let hot = [table(1, 500, 100.0, true), table(2, 500, 250.0, false)];
        assert_eq!(plan(&hot, 700), [false, true]);
    }
}
