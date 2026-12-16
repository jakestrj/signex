//! Precompiled clearance lookup table for [`crate::DrcRules`].
//!
//! Written clearance rules (`ScopedRule`) partition the board's nets into a
//! small set of equivalence classes (e.g. ~10 groups for a 150-net board with
//! class-pair HV rules). Precomputing the winning written clearance per
//! `(net_group_a, net_group_b, object_pair, layer_slot)` turns
//! `DrcRules::clearance_between` from a linear rule scan with `BTreeSet`
//! lookups into an O(1) table read, with exact parity to
//! [`crate::user_rules::pick_between`].

use std::collections::HashMap;

use crate::user_rules::{self, CopperObject, LimitKind, ScopedRule};

/// Sentinel stored in [`ClearanceCache::sides`] when no written clearance rule
/// covers that side (callers fall back to `DrcRules::required(net, net)`).
const NO_WRITTEN_RULE: i64 = i64::MIN;

/// Upper bound on precomputed table entries (~1 MB) so synthetic boards with
/// hundreds of distinct per-net rules fall back cleanly to the uncached scan.
const MAX_TABLE_ENTRIES: usize = 131_072;

/// Number of unordered pairs of `Option<CopperObject>` (4 choices -> 4*5/2).
const OBJ_PAIR_COUNT: usize = 10;

/// Maps `Option<CopperObject>` to `0..4`.
#[inline]
const fn obj_code(obj: Option<CopperObject>) -> usize {
    match obj {
        None => 0,
        Some(CopperObject::Track) => 1,
        Some(CopperObject::Pad) => 2,
        Some(CopperObject::Via) => 3,
    }
}

/// Maps an unordered pair of `Option<CopperObject>` to `0..10`.
#[inline]
const fn obj_pair_slot(a: Option<CopperObject>, b: Option<CopperObject>) -> usize {
    let (x, y) = (obj_code(a), obj_code(b));
    let (lo, hi) = if x <= y { (x, y) } else { (y, x) };
    // Row offsets for upper triangle of 4x4: lo=0 -> 0, lo=1 -> 4, lo=2 -> 7, lo=3 -> 9.
    const ROW_OFFSET: [usize; 4] = [0, 4, 7, 9];
    ROW_OFFSET[lo] + (hi - lo)
}

/// All 10 canonical unordered pairs of `Option<CopperObject>`, matching [`obj_pair_slot`].
const OBJ_PAIRS: [[Option<CopperObject>; 2]; OBJ_PAIR_COUNT] = [
    [None, None],
    [None, Some(CopperObject::Track)],
    [None, Some(CopperObject::Pad)],
    [None, Some(CopperObject::Via)],
    [Some(CopperObject::Track), Some(CopperObject::Track)],
    [Some(CopperObject::Track), Some(CopperObject::Pad)],
    [Some(CopperObject::Track), Some(CopperObject::Via)],
    [Some(CopperObject::Pad), Some(CopperObject::Pad)],
    [Some(CopperObject::Pad), Some(CopperObject::Via)],
    [Some(CopperObject::Via), Some(CopperObject::Via)],
];

/// Fast net-number to equivalence-group lookup.
#[derive(Debug, Clone)]
enum NetGroupMap {
    /// Dense array indexed by net number; out-of-range nets map to group `0`.
    Dense(Vec<u16>),
    /// Fallback for sparse or very large net numbers; absent nets map to group `0`.
    Sparse(HashMap<u32, u16>),
}

impl NetGroupMap {
    #[inline]
    fn get(&self, net: u32) -> usize {
        match self {
            Self::Dense(v) => usize::from(v.get(net as usize).copied().unwrap_or(0)),
            Self::Sparse(m) => usize::from(m.get(&net).copied().unwrap_or(0)),
        }
    }
}

/// Derived cache of written `MinClearance` rules for a [`crate::DrcRules`].
///
/// Purely derived from `(user, copper)` — `PartialEq` treats all caches as
/// equal because `DrcRules::PartialEq` already compares `user` and `copper`.
#[derive(Debug, Clone)]
pub(crate) struct ClearanceCache {
    /// Whether any written rule sets `LimitKind::MinClearance`.
    pub(crate) has_written_clearance: bool,
    /// Present when `has_written_clearance` is true and the table fits within
    /// [`MAX_TABLE_ENTRIES`].
    table: Option<Table>,
}

impl PartialEq for ClearanceCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone)]
struct Table {
    net_groups: NetGroupMap,
    num_groups: usize,
    has_pair_rules: bool,
    has_layer_rules: bool,
    /// Board copper mask this table was built for.
    copper: u32,
    /// For `has_layer_rules`: maps bit index `0..32` to layer slot `0..num_layers`,
    /// or `u8::MAX` if not in `copper`.
    bit_to_slot: [u8; 32],
    num_layers: usize,
    obj_slots: usize,
    /// Flat array indexed by `((ga * num_groups + gb) * obj_slots + obj) * num_layers + layer`.
    /// Value is the winning written `MinClearance` nm for side `ga` facing `gb`,
    /// or [`NO_WRITTEN_RULE`] when no written rule applies to that side.
    sides: Vec<i64>,
}

impl ClearanceCache {
    pub(crate) const EMPTY: Self = Self {
        has_written_clearance: false,
        table: None,
    };

    pub(crate) fn build(rules: &[ScopedRule], copper: u32) -> Self {
        let clearance_rules: Vec<&ScopedRule> = rules
            .iter()
            .filter(|s| {
                s.rule
                    .limits
                    .iter()
                    .any(|l| l.split().0 == LimitKind::MinClearance)
            })
            .collect();
        if clearance_rules.is_empty() {
            return Self::EMPTY;
        }
        let table = Table::build(rules, &clearance_rules, copper);
        Self {
            has_written_clearance: true,
            table,
        }
    }

    /// Look up the clearance between `net_a` and `net_b` on `shared_layers`
    /// with object kinds `objects`, returning `None` only when the cache
    /// cannot answer directly (caller falls back to the uncached scan).
    #[inline]
    pub(crate) fn lookup(
        &self,
        net_a: u32,
        net_b: u32,
        shared_layers: u32,
        objects: [Option<CopperObject>; 2],
        implicit_a: impl FnOnce() -> i64,
        implicit_b: impl FnOnce() -> i64,
    ) -> Option<i64> {
        let table = self.table.as_ref()?;
        let ga = table.net_groups.get(net_a);
        let gb = table.net_groups.get(net_b);
        let obj = if table.has_pair_rules {
            obj_pair_slot(objects[0], objects[1])
        } else {
            0
        };
        let base_ab = ((ga * table.num_groups + gb) * table.obj_slots + obj) * table.num_layers;
        let base_ba = ((gb * table.num_groups + ga) * table.obj_slots + obj) * table.num_layers;

        if !table.has_layer_rules {
            let sa = table.sides[base_ab];
            let sb = table.sides[base_ba];
            let va = if sa == NO_WRITTEN_RULE {
                implicit_a()
            } else {
                sa
            };
            let vb = if sb == NO_WRITTEN_RULE {
                implicit_b()
            } else {
                sb
            };
            return Some(va.max(vb));
        }

        let masked = shared_layers & table.copper;
        if masked == 0 {
            // Item lies on a layer absent from the board stackup: defer to slow path.
            return None;
        }
        let mut req_a: Option<i64> = None;
        let mut req_b: Option<i64> = None;
        let mut most = i64::MIN;
        let mut bits = masked;
        let mut imp_a = Some(implicit_a);
        let mut imp_b = Some(implicit_b);
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let slot = table.bit_to_slot[bit] as usize;
            let sa = table.sides[base_ab + slot];
            let va = if sa == NO_WRITTEN_RULE {
                *req_a.get_or_insert_with(|| (imp_a.take().unwrap())())
            } else {
                sa
            };
            let sb = table.sides[base_ba + slot];
            let vb = if sb == NO_WRITTEN_RULE {
                *req_b.get_or_insert_with(|| (imp_b.take().unwrap())())
            } else {
                sb
            };
            most = most.max(va).max(vb);
        }
        Some(most)
    }
}

impl Table {
    fn build(
        all_rules: &[ScopedRule],
        clearance_rules: &[&ScopedRule],
        copper: u32,
    ) -> Option<Self> {
        let has_pair_rules = clearance_rules.iter().any(|s| s.rule.pair.is_some());
        let has_layer_rules = clearance_rules.iter().any(|s| s.rule.layers.is_some());
        let obj_slots = if has_pair_rules { OBJ_PAIR_COUNT } else { 1 };

        let mut bit_to_slot = [u8::MAX; 32];
        let mut layer_masks: Vec<u32> = Vec::new();
        if has_layer_rules {
            let mut bits = copper;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                bit_to_slot[bit] = layer_masks.len() as u8;
                layer_masks.push(1u32 << bit);
            }
            if layer_masks.is_empty() {
                return None;
            }
        } else {
            layer_masks.push(1);
        }
        let num_layers = layer_masks.len();

        // Partition all nets into equivalence classes by their rule-scope signatures.
        // Group 0 is always the "unmentioned net" class (not in any ScopedRule net set).
        let mut mentioned_nets: Vec<u32> = Vec::new();
        for scoped in clearance_rules {
            scoped.extend_mentioned_nets(&mut mentioned_nets);
        }
        mentioned_nets.sort_unstable();
        mentioned_nets.dedup();

        // Pick a net number guaranteed absent from `mentioned_nets` as the group-0 rep.
        let unmentioned_net = mentioned_nets
            .last()
            .copied()
            .map_or(0, |last| last.wrapping_add(1));
        if mentioned_nets.binary_search(&unmentioned_net).is_ok() {
            return None;
        }
        let sig_of =
            |net: u32| -> Vec<u8> { clearance_rules.iter().map(|s| s.side_of(net)).collect() };

        let mut sig_to_group: HashMap<Vec<u8>, u16> = HashMap::new();
        let mut group_rep: Vec<u32> = Vec::new();
        sig_to_group.insert(sig_of(unmentioned_net), 0);
        group_rep.push(unmentioned_net);

        let mut assigned: Vec<(u32, u16)> = Vec::with_capacity(mentioned_nets.len());
        let mut max_net: u32 = 0;
        for net in mentioned_nets {
            let sig = sig_of(net);
            let group = match sig_to_group.get(&sig) {
                Some(&g) => g,
                None => {
                    let g = u16::try_from(group_rep.len()).ok()?;
                    sig_to_group.insert(sig, g);
                    group_rep.push(net);
                    g
                }
            };
            if group != 0 {
                assigned.push((net, group));
                max_net = max_net.max(net);
            }
        }

        let num_groups = group_rep.len();
        let total_entries = num_groups
            .checked_mul(num_groups)?
            .checked_mul(obj_slots)?
            .checked_mul(num_layers)?;
        if total_entries > MAX_TABLE_ENTRIES {
            return None;
        }

        let net_groups = if max_net <= 8192 {
            let mut dense = vec![0u16; max_net as usize + 1];
            for (net, group) in assigned {
                dense[net as usize] = group;
            }
            NetGroupMap::Dense(dense)
        } else {
            NetGroupMap::Sparse(assigned.into_iter().collect())
        };

        let mut sides = vec![NO_WRITTEN_RULE; total_entries];
        let obj_iter_count = if has_pair_rules { OBJ_PAIR_COUNT } else { 1 };
        for (ga, &rep_a) in group_rep.iter().enumerate() {
            for (gb, &rep_b) in group_rep.iter().enumerate() {
                for obj_idx in 0..obj_iter_count {
                    let objects = OBJ_PAIRS[obj_idx];
                    for (layer_idx, &layer_mask) in layer_masks.iter().enumerate() {
                        let slot =
                            ((ga * num_groups + gb) * obj_slots + obj_idx) * num_layers + layer_idx;
                        if let Some((nm, _)) = user_rules::pick_between(
                            all_rules,
                            LimitKind::MinClearance,
                            rep_a,
                            Some(rep_b),
                            layer_mask,
                            objects,
                        ) {
                            sides[slot] = nm;
                        }
                    }
                }
            }
        }

        Some(Self {
            net_groups,
            num_groups,
            has_pair_rules,
            has_layer_rules,
            copper,
            bit_to_slot,
            num_layers,
            obj_slots,
            sides,
        })
    }
}

#[cfg(test)]
mod tests {
    use pcb_geom::{CopperItem, ItemRef, PointNm, Shape, layer_mask};
    use signex_types::net_class::NetClass;
    use signex_types::pcb::{NetDef, PcbBoard};
    use signex_types::violation::Severity;
    use uuid::Uuid;

    use crate::DrcRules;
    use crate::user_rules::{CopperObject, Limit, NetScope, UserRule};

    fn board_with_nets() -> (PcbBoard, Vec<NetClass>) {
        let mut board = crate::tests::board(vec![], vec![], vec![]);
        board.layers = ["TopCopper", "Inner1Copper", "BottomCopper"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| signex_types::pcb::LayerDef {
                id: i as u8,
                name: name.into(),
                layer_type: "signal".into(),
                display_name: String::new(),
            })
            .collect();
        board.nets = vec![
            NetDef {
                number: 1,
                name: "HV+".into(),
            },
            NetDef {
                number: 2,
                name: "GLV_A".into(),
            },
            NetDef {
                number: 3,
                name: "GLV_B".into(),
            },
            NetDef {
                number: 4,
                name: "OTHER".into(),
            },
        ];
        let mut hv = NetClass::named("HV");
        hv.nets = vec!["HV+".into()];
        hv.clearance = 0.5;
        let mut glv = NetClass::named("GLV");
        glv.patterns = vec!["GLV_*".into()];
        glv.clearance = 0.2;
        (board, vec![hv, glv])
    }

    fn item(kind: usize, net: u32, layers: u32) -> CopperItem {
        let id = Uuid::from_u128(u128::from(net) * 10 + kind as u128);
        let item = match kind {
            0 => ItemRef::Track(id),
            1 => ItemRef::Pad {
                footprint: id,
                pad: id,
            },
            2 => ItemRef::Via(id),
            _ => ItemRef::Text(id),
        };
        CopperItem {
            item,
            net,
            layers,
            shape: Shape::Disc {
                center: PointNm::ORIGIN,
                radius: 100_000,
            },
            pad_center: None,
        }
    }

    #[test]
    fn clearance_cache_matches_uncached_across_class_layer_and_object_rules() {
        let (board, classes) = board_with_nets();
        let top = layer_mask(std::iter::once("TopCopper"));
        let inner = layer_mask(std::iter::once("Inner1Copper"));
        let bottom = layer_mask(std::iter::once("BottomCopper"));
        let user_rules = vec![
            UserRule {
                name: "base".into(),
                severity: Severity::Error,
                message: None,
                nets: NetScope::Board,
                layers: None,
                pair: None,
                limits: vec![Limit::MinClearance(254_000)],
            },
            UserRule {
                name: "hv_glv".into(),
                severity: Severity::Error,
                message: None,
                nets: NetScope::ClassPair("HV".into(), "GLV".into()),
                layers: None,
                pair: None,
                limits: vec![Limit::MinClearance(3_000_000)],
            },
            UserRule {
                name: "inner_track_pad".into(),
                severity: Severity::Error,
                message: None,
                nets: NetScope::Class("GLV".into()),
                layers: Some(inner),
                pair: Some([CopperObject::Track, CopperObject::Pad]),
                limits: vec![Limit::MinClearance(400_000)],
            },
            UserRule {
                name: "net4_top".into(),
                severity: Severity::Warning,
                message: None,
                nets: NetScope::Net("OTHER".into()),
                layers: Some(top),
                pair: None,
                limits: vec![Limit::MinClearance(600_000)],
            },
        ];
        let rules = DrcRules::for_board(&board, &classes)
            .unwrap()
            .with_user_rules(&board, &classes, user_rules);

        let nets = [0u32, 1, 2, 3, 4, 99];
        let layer_masks = [top, inner, bottom, top | inner, top | bottom, u32::MAX];
        for &na in &nets {
            for &nb in &nets {
                for ka in 0..4 {
                    for kb in 0..4 {
                        for &la in &layer_masks {
                            for &lb in &layer_masks {
                                let a = item(ka, na, la);
                                let b = item(kb, nb, lb);
                                let shared = la & lb;
                                let expected = if shared == 0 {
                                    0
                                } else {
                                    rules.required_between(&a, &b, shared).0
                                };
                                assert_eq!(
                                    rules.clearance_between(&a, &b),
                                    expected,
                                    "mismatch na={na} nb={nb} ka={ka} kb={kb} la={la:#x} lb={lb:#x}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
