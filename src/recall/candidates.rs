use super::Candidate;
use std::collections::HashMap;

#[derive(Clone, Copy)]
pub(super) enum Pass {
    Primary,
    Synonym,
    Question,
}

/// A grouped posting list supplies a bounded, fairly dense range of IDs.
/// Keep small and sparse result sets on the ordinary map. Outliers can
/// still arrive from later queries, chunks, and the substring fallback.
#[derive(Default)]
pub(super) struct Candidates {
    by_id: Vec<Option<Candidate>>,
    present: usize,
    other: HashMap<i64, Candidate>,
}

impl Candidates {
    pub(super) fn apply(&mut self, pass: Pass, rows: &[(i64, f64)]) {
        if !matches!(pass, Pass::Question) {
            self.prepare(rows);
        }
        for &(id, score) in rows {
            let hit = match pass {
                // Question terms may improve an existing hit. A new hit
                // here would have bypassed the subject and date filters.
                Pass::Question => {
                    let Some(hit) = self.get_mut(&id) else {
                        continue;
                    };
                    hit
                }
                Pass::Primary | Pass::Synonym => self.insert(
                    id,
                    Candidate {
                        tier: if matches!(pass, Pass::Primary) { 3 } else { 2 },
                        ..Default::default()
                    },
                ),
            };
            if matches!(pass, Pass::Synonym) && hit.tier == 3 {
                hit.synonym = hit.synonym.max(score);
            } else {
                hit.bm25 = hit.bm25.max(score);
            }
        }
    }

    fn prepare(&mut self, rows: &[(i64, f64)]) {
        if rows.len() < 128 || !self.is_empty() {
            return;
        }
        let Some(last) = rows
            .iter()
            .map(|r| r.0)
            .max()
            .and_then(|k| usize::try_from(k).ok())
        else {
            return;
        };
        if last <= super::frequencies::MAX_SIZE && last <= rows.len().saturating_mul(12) {
            self.by_id.resize_with(last + 1, || None);
        }
    }

    pub(super) fn insert(&mut self, id: i64, candidate: Candidate) -> &mut Candidate {
        if let Some(slot) = usize::try_from(id).ok().and_then(|i| self.by_id.get_mut(i)) {
            self.present += usize::from(slot.is_none());
            slot.get_or_insert(candidate)
        } else {
            self.other.entry(id).or_insert(candidate)
        }
    }

    pub(super) fn get_mut(&mut self, &id: &i64) -> Option<&mut Candidate> {
        if let Some(slot) = usize::try_from(id).ok().and_then(|i| self.by_id.get_mut(i)) {
            slot.as_mut()
        } else {
            self.other.get_mut(&id)
        }
    }

    fn get(&self, &id: &i64) -> Option<&Candidate> {
        if let Some(slot) = usize::try_from(id).ok().and_then(|i| self.by_id.get(i)) {
            slot.as_ref()
        } else {
            self.other.get(&id)
        }
    }

    pub(super) fn contains_key(&self, id: &i64) -> bool {
        self.get(id).is_some()
    }

    pub(super) fn remove(&mut self, &id: &i64) {
        if let Some(slot) = usize::try_from(id).ok().and_then(|i| self.by_id.get_mut(i)) {
            self.present -= usize::from(slot.take().is_some());
        } else {
            self.other.remove(&id);
        }
    }

    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut Candidate> {
        self.by_id
            .iter_mut()
            .flatten()
            .chain(self.other.values_mut())
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = i64> + '_ {
        self.by_id
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.is_some().then_some(i as i64))
            .chain(self.other.keys().copied())
    }

    pub(super) fn len(&self) -> usize {
        self.present + self.other.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.present == 0 && self.other.is_empty()
    }
}

impl std::ops::Index<&i64> for Candidates {
    type Output = Candidate;
    fn index(&self, id: &i64) -> &Candidate {
        self.get(id).expect("candidate id was collected")
    }
}

#[cfg(test)]
impl FromIterator<(i64, Candidate)> for Candidates {
    fn from_iter<T: IntoIterator<Item = (i64, Candidate)>>(iter: T) -> Self {
        Self {
            other: iter.into_iter().collect(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_and_streamed_hits_keep_the_same_ids_tiers_and_maxima() {
        let mut primary = (1..=512).map(|i| (i, i as f64)).collect::<Vec<_>>();
        primary.extend([(3, 1.), (512, 600.), (3, 7.)]);
        let secondary = [
            (2, 90.),
            (1, 42.),
            (2, 5.),
            (-3, 51.),
            (735, 31.),
            (0, 6.),
            (i64::MAX, 77.),
        ];
        let question = [(3, 17.), (1, 0.), (666, 42.), (-3, 27.)];
        let mut dense = Candidates::default();
        let mut sparse = Candidates::default();
        for (pass, rows) in [
            (Pass::Primary, primary.as_slice()),
            (Pass::Synonym, &secondary),
            (Pass::Question, &question),
        ] {
            dense.apply(pass, rows);
            for row in rows {
                sparse.apply(pass, std::slice::from_ref(row));
            }
        }
        assert_eq!(dense.by_id.len(), 513);
        assert!(sparse.by_id.is_empty());
        assert_eq!(dense.len(), 516);
        assert_eq!(
            (dense[&2].tier, dense[&2].bm25, dense[&2].synonym),
            (3, 2., 90.)
        );
        assert_eq!((dense[&-3].tier, dense[&-3].bm25), (2, 51.));
        assert_eq!(dense[&512].bm25, 600.);
        assert_eq!(dense[&3].bm25, 17.);
        assert!(!dense.contains_key(&666));
        for map in [&mut dense, &mut sparse] {
            map.remove(&735);
            map.remove(&33);
            map.remove(&33);
            assert!(!map.contains_key(&33));
            assert!(!map.contains_key(&735));
            assert_eq!(map.len(), 514);
            for v in map.values_mut() {
                v.bm25 += v.synonym * 0.20;
            }
        }
        let all = |m: &Candidates| {
            let mut rows = m
                .keys()
                .map(|k| (k, m[&k].tier, m[&k].bm25.to_bits()))
                .collect::<Vec<_>>();
            rows.sort_unstable();
            rows
        };
        assert_eq!(all(&dense), all(&sparse));
        let mut high = Candidates::default();
        high.apply(Pass::Primary, &[(i64::MAX, 1.); 256]);
        assert_eq!(high.len(), 1);
        assert!(high.by_id.is_empty());
    }
}
