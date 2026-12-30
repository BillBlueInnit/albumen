//! Visually Similar Photo clustering facade using 64-bit `dHash`/`pHash`
//! Hamming distance thresholds (M3, ADR 0010).
//!
//! Clustering is strictly exact (zero false negatives and zero false positives)
//! for every threshold in `0..=MAX_HAMMING_THRESHOLD`:
//! * Identical hashes are collapsed into super-nodes in $O(n)$ before pairing
//!   so massive exact-duplicate sets never trigger quadratic bucket blow-ups.
//! * `d == 0`: exact hash table ($O(n)$).
//! * `1..=3`: 4×16-bit pigeonhole band hashing.
//! * `4..=7`: 8×8-bit pigeonhole band arrays.
//! * `8..=16`: pairwise scan for small unique sets (`<= 2000`), or iterative
//!   BK-tree (triangle inequality, zero recursion) for larger unique sets.
//! * Connected components are merged with iterative path-halving Union-Find.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::Path;

use albumen_db::{list_dhash_candidates, open_index_reader};
use albumen_model::{FileId, FileStatus};

use crate::EngineError;
use crate::dedupe::has_copy_suffix;

const MAX_COMPARISONS: u64 = 100_000_000;

fn charge(remaining: &mut u64, cost: u64) -> Result<(), EngineError> {
    *remaining = remaining.checked_sub(cost).ok_or_else(|| {
        EngineError::InvalidArgument("similarity comparison limit exceeded".to_owned())
    })?;
    Ok(())
}

/// Maximum supported Hamming distance threshold for perceptual similarity clustering.
pub const MAX_HAMMING_THRESHOLD: u32 = 16;

const SMALL_UNIQUE_PAIRWISE_LIMIT: usize = 2_000;

/// Minimal input item supplied to [`SimilarService::cluster_by_hamming`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimilarItemInput {
    pub file_id: FileId,
    pub dhash: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// One member inside a [`SimilarCluster`] with its distance from the anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimilarMember {
    pub file_id: FileId,
    pub dhash: u64,
    pub distance_from_anchor: u32,
}

/// Group of visually similar items within a configured Hamming threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimilarCluster {
    pub anchor_id: FileId,
    pub anchor_dhash: u64,
    pub members: Vec<SimilarMember>,
}

/// Enriched input item carrying locality/path/mtime metadata for keep-best selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimilarCandidateInput {
    pub file_id: FileId,
    pub dhash: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub rel_path: String,
    pub mtime_ns: i64,
    pub status: FileStatus,
    pub is_cloud_placeholder: bool,
    /// The photo has a moving part.
    pub is_live: bool,
}

/// One member inside a [`SimilarKeepCluster`] with its distance from the recommended keep copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimilarKeepMember {
    pub file_id: FileId,
    pub dhash: u64,
    pub distance_to_keep: u32,
    pub is_recommended_keep: bool,
    pub is_cloud_placeholder: bool,
}

/// Similarity cluster carrying a deterministic keep-best recommendation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimilarKeepCluster {
    pub recommended_keep_file_id: FileId,
    pub keep_dhash: u64,
    pub members: Vec<SimilarKeepMember>,
}

/// Concrete visual-similarity clustering facade.
#[derive(Debug, Default, Clone, Copy)]
pub struct SimilarService;

impl SimilarService {
    /// Loads `dHash` candidates from `cache/index.db` at `index_db_path` and
    /// clusters visually similar items within `max_distance` using keep-best
    /// ranking.
    pub fn find_similar_from_index(
        index_db_path: &Path,
        include_offline: bool,
        max_distance: u32,
    ) -> Result<Vec<SimilarKeepCluster>, EngineError> {
        let reader = open_index_reader(index_db_path)?;
        let candidates = list_dhash_candidates(&reader, include_offline)?;
        let inputs: Vec<SimilarCandidateInput> = candidates
            .into_iter()
            .map(|c| SimilarCandidateInput {
                file_id: c.file_id,
                dhash: c.dhash,
                width: c.width,
                height: c.height,
                rel_path: c.rel_path,
                mtime_ns: c.mtime_ns,
                status: if c.is_cloud_placeholder {
                    FileStatus::CloudPlaceholder
                } else if c.is_online {
                    c.status
                } else {
                    FileStatus::Offline
                },
                is_cloud_placeholder: c.is_cloud_placeholder,
                is_live: c.is_live,
            })
            .collect();
        Self::cluster_with_keep_best(&inputs, max_distance)
    }

    /// Clusters `items` whose 64-bit hash Hamming distance is `<= max_distance`
    /// (clamped to [`MAX_HAMMING_THRESHOLD`]).
    ///
    /// Returns only groups with at least two members, ordered by descending
    /// member count and then ascending smallest `file_id` in the cluster.
    /// The cluster anchor is chosen by highest pixel area, then lowest `file_id`.
    pub fn cluster_by_hamming(
        items: &[SimilarItemInput],
        max_distance: u32,
    ) -> Result<Vec<SimilarCluster>, EngineError> {
        let hashes: Vec<u64> = items.iter().map(|it| it.dhash).collect();
        let components = cluster_hashes_exact(&hashes, max_distance)?;

        let mut clusters = Vec::with_capacity(components.len());
        for comp in components {
            let Some(&anchor_idx) = comp.iter().min_by_key(|&&idx| {
                let it = &items[idx];
                (Reverse(pixel_area(it.width, it.height)), it.file_id)
            }) else {
                continue;
            };
            let anchor = &items[anchor_idx];
            let min_file_id = comp
                .iter()
                .map(|&idx| items[idx].file_id)
                .min()
                .unwrap_or(anchor.file_id);

            let mut members: Vec<SimilarMember> = comp
                .into_iter()
                .map(|idx| {
                    let it = &items[idx];
                    SimilarMember {
                        file_id: it.file_id,
                        dhash: it.dhash,
                        distance_from_anchor: (it.dhash ^ anchor.dhash).count_ones(),
                    }
                })
                .collect();
            members.sort_by_key(|m| (m.distance_from_anchor, m.file_id));

            clusters.push((
                min_file_id,
                SimilarCluster {
                    anchor_id: anchor.file_id,
                    anchor_dhash: anchor.dhash,
                    members,
                },
            ));
        }

        clusters.sort_by_key(|(min_id, c)| (Reverse(c.members.len()), *min_id, c.anchor_id));
        Ok(clusters.into_iter().map(|(_, c)| c).collect())
    }

    /// Clusters enriched `items` by Hamming distance (`<= max_distance`, clamped
    /// to [`MAX_HAMMING_THRESHOLD`]) and picks `recommended_keep_file_id` via:
    /// 1. online non-cloud < offline < cloud placeholder,
    /// 2. Live Photos, whose moving part a still copy lacks,
    /// 3. highest pixel area (`width * height`),
    /// 4. clean path without copy suffixes (e.g. `" (1)"`, `"_copy"`, `" - Copy"`),
    /// 5. shortest path character length,
    /// 6. earliest `mtime_ns`,
    /// 7. lowest `file_id`.
    pub fn cluster_with_keep_best(
        items: &[SimilarCandidateInput],
        max_distance: u32,
    ) -> Result<Vec<SimilarKeepCluster>, EngineError> {
        let hashes: Vec<u64> = items.iter().map(|it| it.dhash).collect();
        let components = cluster_hashes_exact(&hashes, max_distance)?;

        let mut clusters = Vec::with_capacity(components.len());
        for comp in components {
            let Some(&keep_idx) = comp.iter().min_by_key(|&&idx| {
                let it = &items[idx];
                (
                    locality_tier(it.status, it.is_cloud_placeholder),
                    !it.is_live,
                    Reverse(pixel_area(it.width, it.height)),
                    has_copy_suffix(&it.rel_path),
                    it.rel_path.chars().count(),
                    it.mtime_ns,
                    it.file_id,
                )
            }) else {
                continue;
            };
            let keep = &items[keep_idx];
            let min_file_id = comp
                .iter()
                .map(|&idx| items[idx].file_id)
                .min()
                .unwrap_or(keep.file_id);

            let mut members: Vec<SimilarKeepMember> = comp
                .into_iter()
                .map(|idx| {
                    let it = &items[idx];
                    SimilarKeepMember {
                        file_id: it.file_id,
                        dhash: it.dhash,
                        distance_to_keep: (it.dhash ^ keep.dhash).count_ones(),
                        is_recommended_keep: idx == keep_idx,
                        is_cloud_placeholder: it.is_cloud_placeholder
                            || it.status == FileStatus::CloudPlaceholder,
                    }
                })
                .collect();
            members.sort_by_key(|m| (!m.is_recommended_keep, m.distance_to_keep, m.file_id));

            clusters.push((
                min_file_id,
                SimilarKeepCluster {
                    recommended_keep_file_id: keep.file_id,
                    keep_dhash: keep.dhash,
                    members,
                },
            ));
        }

        clusters.sort_by_key(|(min_id, c)| {
            (
                Reverse(c.members.len()),
                *min_id,
                c.recommended_keep_file_id,
            )
        });
        Ok(clusters.into_iter().map(|(_, c)| c).collect())
    }
}

fn pixel_area(width: Option<u32>, height: Option<u32>) -> u64 {
    u64::from(width.unwrap_or(0)).saturating_mul(u64::from(height.unwrap_or(0)))
}

fn locality_tier(status: FileStatus, is_cloud_placeholder: bool) -> u8 {
    if is_cloud_placeholder || status == FileStatus::CloudPlaceholder {
        2
    } else if status == FileStatus::Online {
        0
    } else {
        1
    }
}

struct HashNode {
    hash: u64,
    members: Vec<usize>,
}

struct DisjointSet {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl DisjointSet {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
            rank: vec![0; len],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let grand = self.parent[self.parent[x]];
            self.parent[x] = grand;
            x = grand;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        match self.rank[ra].cmp(&self.rank[rb]) {
            std::cmp::Ordering::Less => self.parent[ra] = rb,
            std::cmp::Ordering::Greater => self.parent[rb] = ra,
            std::cmp::Ordering::Equal => {
                self.parent[rb] = ra;
                self.rank[ra] = self.rank[ra].saturating_add(1);
            }
        }
    }
}

struct BkNode {
    node_idx: usize,
    hash: u64,
    children: Vec<(u8, usize)>,
}

struct BkTree {
    nodes: Vec<BkNode>,
    stack: Vec<usize>,
}

impl BkTree {
    fn with_capacity(cap: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(cap),
            stack: Vec::with_capacity(64),
        }
    }

    fn query_and_union(
        &mut self,
        node_idx: usize,
        hash: u64,
        threshold: u32,
        dsu: &mut DisjointSet,
        budget: &mut u64,
    ) -> Result<(), EngineError> {
        if self.nodes.is_empty() {
            return Ok(());
        }
        self.stack.clear();
        self.stack.push(0);
        while let Some(cur_id) = self.stack.pop() {
            charge(budget, 1)?;
            let cur = &self.nodes[cur_id];
            let dist = (hash ^ cur.hash).count_ones();
            if dist <= threshold {
                dsu.union(node_idx, cur.node_idx);
            }
            let lo = dist.saturating_sub(threshold);
            let hi = dist.saturating_add(threshold);
            for &(edge_dist, child_id) in &cur.children {
                let ed = u32::from(edge_dist);
                if ed >= lo && ed <= hi {
                    self.stack.push(child_id);
                }
            }
        }
        Ok(())
    }

    fn insert(&mut self, node_idx: usize, hash: u64, budget: &mut u64) -> Result<(), EngineError> {
        let new_id = self.nodes.len();
        if new_id == 0 {
            self.nodes.push(BkNode {
                node_idx,
                hash,
                children: Vec::new(),
            });
            return Ok(());
        }
        let mut cur_id = 0usize;
        loop {
            charge(budget, 1)?;
            let dist = (hash ^ self.nodes[cur_id].hash).count_ones() as u8;
            if let Some(&(_, next_id)) = self.nodes[cur_id]
                .children
                .iter()
                .find(|&&(edge_dist, _)| edge_dist == dist)
            {
                cur_id = next_id;
            } else {
                self.nodes[cur_id].children.push((dist, new_id));
                self.nodes.push(BkNode {
                    node_idx,
                    hash,
                    children: Vec::new(),
                });
                return Ok(());
            }
        }
    }
}

fn cluster_hashes_exact(hashes: &[u64], max_distance: u32) -> Result<Vec<Vec<usize>>, EngineError> {
    if hashes.len() < 2 {
        return Ok(Vec::new());
    }
    let threshold = max_distance.min(MAX_HAMMING_THRESHOLD);

    // Step 1: Collapse identical hashes into super-nodes in O(n).
    let mut node_by_hash: HashMap<u64, usize> = HashMap::new();
    let mut nodes: Vec<HashNode> = Vec::new();
    for (item_idx, &hash) in hashes.iter().enumerate() {
        if let Some(&node_id) = node_by_hash.get(&hash) {
            nodes[node_id].members.push(item_idx);
        } else {
            let node_id = nodes.len();
            node_by_hash.insert(hash, node_id);
            nodes.push(HashNode {
                hash,
                members: vec![item_idx],
            });
        }
    }
    drop(node_by_hash);

    if threshold == 0 {
        return Ok(nodes
            .into_iter()
            .filter_map(|n| (n.members.len() >= 2).then_some(n.members))
            .collect());
    }

    let n_unique = nodes.len();
    let mut dsu = DisjointSet::new(n_unique);

    if n_unique >= 2 {
        if n_unique <= SMALL_UNIQUE_PAIRWISE_LIMIT {
            union_pairwise(&nodes, threshold, &mut dsu);
        } else if threshold <= 3 {
            union_bands_16bit(&nodes, threshold, &mut dsu)?;
        } else if threshold <= 7 {
            union_bands_8bit(&nodes, threshold, &mut dsu)?;
        } else {
            union_bk_tree(&nodes, threshold, &mut dsu)?;
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for (node_id, node) in nodes.into_iter().enumerate() {
        let root = dsu.find(node_id);
        groups.entry(root).or_default().extend(node.members);
    }

    Ok(groups
        .into_values()
        .filter(|members| members.len() >= 2)
        .collect())
}

fn union_pairwise(nodes: &[HashNode], threshold: u32, dsu: &mut DisjointSet) {
    let n = nodes.len();
    for i in 0..n {
        let hash_i = nodes[i].hash;
        let mut root_i = dsu.find(i);
        for (j, node_j) in nodes.iter().enumerate().skip(i + 1) {
            if dsu.find(j) == root_i {
                continue;
            }
            if (hash_i ^ node_j.hash).count_ones() <= threshold {
                dsu.union(root_i, j);
                root_i = dsu.find(root_i);
            }
        }
    }
}

fn union_bands_16bit(
    nodes: &[HashNode],
    threshold: u32,
    dsu: &mut DisjointSet,
) -> Result<(), EngineError> {
    let mut budget = MAX_COMPARISONS;
    let mut buckets: HashMap<u16, Vec<usize>> = HashMap::new();
    for band in 0..4u32 {
        let shift = band * 16;
        buckets.clear();
        for (node_id, node) in nodes.iter().enumerate() {
            let key = ((node.hash >> shift) & 0xFFFF) as u16;
            buckets.entry(key).or_default().push(node_id);
        }
        for bucket in buckets.values() {
            let n = bucket.len() as u64;
            charge(&mut budget, n.saturating_mul(n.saturating_sub(1)) / 2)?;
            union_bucket(bucket, nodes, threshold, dsu);
        }
    }
    Ok(())
}

fn union_bands_8bit(
    nodes: &[HashNode],
    threshold: u32,
    dsu: &mut DisjointSet,
) -> Result<(), EngineError> {
    let mut budget = MAX_COMPARISONS;
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); 256];
    for band in 0..8u32 {
        let shift = band * 8;
        for bucket in &mut buckets {
            bucket.clear();
        }
        for (node_id, node) in nodes.iter().enumerate() {
            let key = ((node.hash >> shift) & 0xFF) as usize;
            buckets[key].push(node_id);
        }
        for bucket in &buckets {
            let n = bucket.len() as u64;
            charge(&mut budget, n.saturating_mul(n.saturating_sub(1)) / 2)?;
            union_bucket(bucket, nodes, threshold, dsu);
        }
    }
    Ok(())
}

fn union_bucket(bucket: &[usize], nodes: &[HashNode], threshold: u32, dsu: &mut DisjointSet) {
    if bucket.len() < 2 {
        return;
    }
    for (pos, &u) in bucket.iter().enumerate() {
        let hash_u = nodes[u].hash;
        let mut root_u = dsu.find(u);
        for &v in &bucket[pos + 1..] {
            if dsu.find(v) == root_u {
                continue;
            }
            if (hash_u ^ nodes[v].hash).count_ones() <= threshold {
                dsu.union(root_u, v);
                root_u = dsu.find(root_u);
            }
        }
    }
}

fn union_bk_tree(
    nodes: &[HashNode],
    threshold: u32,
    dsu: &mut DisjointSet,
) -> Result<(), EngineError> {
    let mut budget = MAX_COMPARISONS;
    let mut tree = BkTree::with_capacity(nodes.len());
    for (node_id, node) in nodes.iter().enumerate() {
        tree.query_and_union(node_id, node.hash, threshold, dsu, &mut budget)?;
        tree.insert(node_id, node.hash, &mut budget)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);

    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }
    }

    fn brute_force_components(hashes: &[u64], max_distance: u32) -> Vec<Vec<usize>> {
        let mut dsu = DisjointSet::new(hashes.len());
        for i in 0..hashes.len() {
            for j in (i + 1)..hashes.len() {
                if (hashes[i] ^ hashes[j]).count_ones() <= max_distance {
                    dsu.union(i, j);
                }
            }
        }
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for i in 0..hashes.len() {
            groups.entry(dsu.find(i)).or_default().push(i);
        }
        let mut out: Vec<Vec<usize>> = groups
            .into_values()
            .filter(|g| g.len() >= 2)
            .map(|mut g| {
                g.sort_unstable();
                g
            })
            .collect();
        out.sort();
        out
    }

    fn normalize_components(mut comps: Vec<Vec<usize>>) -> Vec<Vec<usize>> {
        for c in &mut comps {
            c.sort_unstable();
        }
        comps.sort();
        comps
    }

    fn assert_strategy_matches_brute_force(hashes: &[u64], threshold: u32) {
        let expected = brute_force_components(hashes, threshold);
        let mut nodes: Vec<HashNode> = Vec::new();
        let mut by_hash: HashMap<u64, usize> = HashMap::new();
        for (idx, &h) in hashes.iter().enumerate() {
            if let Some(&nid) = by_hash.get(&h) {
                nodes[nid].members.push(idx);
            } else {
                let nid = nodes.len();
                by_hash.insert(h, nid);
                nodes.push(HashNode {
                    hash: h,
                    members: vec![idx],
                });
            }
        }
        let collect = |dsu: &mut DisjointSet| -> Vec<Vec<usize>> {
            let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
            for (nid, node) in nodes.iter().enumerate() {
                groups
                    .entry(dsu.find(nid))
                    .or_default()
                    .extend(node.members.iter().copied());
            }
            normalize_components(groups.into_values().filter(|g| g.len() >= 2).collect())
        };

        assert_eq!(
            normalize_components(cluster_hashes_exact(hashes, threshold).unwrap()),
            expected,
            "cluster_hashes_exact mismatch at d={threshold}"
        );

        let mut dsu_pw = DisjointSet::new(nodes.len());
        union_pairwise(&nodes, threshold, &mut dsu_pw);
        assert_eq!(
            collect(&mut dsu_pw),
            expected,
            "pairwise mismatch d={threshold}"
        );

        if threshold <= 3 {
            let mut dsu_b16 = DisjointSet::new(nodes.len());
            union_bands_16bit(&nodes, threshold, &mut dsu_b16).unwrap();
            assert_eq!(
                collect(&mut dsu_b16),
                expected,
                "bands16 mismatch d={threshold}"
            );
        }
        if threshold <= 7 {
            let mut dsu_b8 = DisjointSet::new(nodes.len());
            union_bands_8bit(&nodes, threshold, &mut dsu_b8).unwrap();
            assert_eq!(
                collect(&mut dsu_b8),
                expected,
                "bands8 mismatch d={threshold}"
            );
        }
        let mut dsu_bk = DisjointSet::new(nodes.len());
        union_bk_tree(&nodes, threshold, &mut dsu_bk).unwrap();
        assert_eq!(
            collect(&mut dsu_bk),
            expected,
            "bk_tree mismatch d={threshold}"
        );
    }

    #[test]
    fn exact_recall_and_precision_match_brute_force_across_all_strategies() {
        let mut rng = Lcg(0xA1B0_1234_5678_9EF0);
        // Generate clustered islands + uniform noise so every threshold hits real edges.
        let mut hashes = Vec::with_capacity(280);
        for _ in 0..20 {
            let center = rng.next_u64();
            hashes.push(center);
            for _ in 0..6 {
                let mut h = center;
                let flips = (rng.next_u64() % 18) as u32;
                for _ in 0..flips {
                    h ^= 1u64 << (rng.next_u64() % 64);
                }
                hashes.push(h);
            }
        }
        // Inject exact duplicates and pure random hashes.
        for i in 0..20 {
            hashes.push(hashes[i * 7]);
        }
        for _ in 0..120 {
            hashes.push(rng.next_u64());
        }

        for threshold in [0u32, 3, 7, 10, 16] {
            assert_strategy_matches_brute_force(&hashes, threshold);
        }
    }

    #[test]
    fn threshold_is_clamped_at_max_hamming_threshold() {
        let items = [
            SimilarItemInput {
                file_id: FileId(1),
                dhash: 0,
                width: Some(100),
                height: Some(100),
            },
            SimilarItemInput {
                file_id: FileId(2),
                dhash: (1u64 << 17) - 1, // distance 17
                width: Some(100),
                height: Some(100),
            },
        ];
        assert!(
            SimilarService::cluster_by_hamming(&items, 64)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ten_thousand_identical_hashes_collapse_in_linear_time() {
        let items: Vec<SimilarItemInput> = (1..=10_000i64)
            .map(|id| SimilarItemInput {
                file_id: FileId(id),
                dhash: 0xDEAD_BEEF_CAFE_BABE,
                width: Some(4000),
                height: Some(3000),
            })
            .collect();
        let clusters = SimilarService::cluster_by_hamming(&items, 7).unwrap();
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].anchor_id, FileId(1));
        assert_eq!(clusters[0].members.len(), 10_000);
        assert!(
            clusters[0]
                .members
                .iter()
                .all(|m| m.distance_from_anchor == 0)
        );
    }

    #[test]
    fn keep_best_never_prefers_cloud_or_low_res_or_copy_suffix() {
        let items = [
            SimilarCandidateInput {
                file_id: FileId(1),
                dhash: 0b0000,
                width: Some(8000),
                height: Some(6000),
                rel_path: "a.jpg".to_owned(),
                mtime_ns: 100,
                status: FileStatus::Online,
                is_cloud_placeholder: true,
                is_live: false,
            },
            SimilarCandidateInput {
                file_id: FileId(2),
                dhash: 0b0001,
                width: Some(2000),
                height: Some(1500),
                rel_path: "b.jpg".to_owned(),
                mtime_ns: 100,
                status: FileStatus::Offline,
                is_cloud_placeholder: false,
                is_live: false,
            },
            SimilarCandidateInput {
                file_id: FileId(3),
                dhash: 0b0011,
                width: Some(1200),
                height: Some(900),
                rel_path: "c.jpg".to_owned(),
                mtime_ns: 200,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
                is_live: false,
            },
            SimilarCandidateInput {
                file_id: FileId(4),
                dhash: 0b0010,
                width: Some(4000),
                height: Some(3000),
                rel_path: "2026/IMG_0001 (1).jpg".to_owned(),
                mtime_ns: 300,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
                is_live: false,
            },
            SimilarCandidateInput {
                file_id: FileId(5),
                dhash: 0b0110,
                width: Some(4000),
                height: Some(3000),
                rel_path: "2026/IMG_0001.jpg".to_owned(),
                mtime_ns: 300,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
                is_live: false,
            },
            // Singleton far away must be excluded.
            SimilarCandidateInput {
                file_id: FileId(99),
                dhash: u64::MAX,
                width: Some(4000),
                height: Some(3000),
                rel_path: "solo.jpg".to_owned(),
                mtime_ns: 1,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
                is_live: false,
            },
        ];

        let clusters = SimilarService::cluster_with_keep_best(&items, 4).unwrap();
        assert_eq!(clusters.len(), 1);
        let c = &clusters[0];
        assert_eq!(c.recommended_keep_file_id, FileId(5));
        assert_eq!(c.keep_dhash, 0b0110);
        assert_eq!(c.members.len(), 5);
        assert!(c.members[0].is_recommended_keep);
        assert_eq!(c.members[0].distance_to_keep, 0);
        let cloud_member = c
            .members
            .iter()
            .find(|m| m.file_id == FileId(1))
            .expect("cloud member present");
        assert!(cloud_member.is_cloud_placeholder);
        assert_eq!(cloud_member.distance_to_keep, 2);
    }

    #[test]
    fn clusters_are_ordered_by_size_desc_then_min_file_id_asc_and_exclude_singletons() {
        let items = [
            SimilarItemInput {
                file_id: FileId(50),
                dhash: 0x0000,
                width: Some(100),
                height: Some(100),
            },
            SimilarItemInput {
                file_id: FileId(10),
                dhash: 0x0001,
                width: Some(400),
                height: Some(300),
            },
            SimilarItemInput {
                file_id: FileId(30),
                dhash: 0xFF00_0000_0000_0000,
                width: Some(100),
                height: Some(100),
            },
            SimilarItemInput {
                file_id: FileId(31),
                dhash: 0xFF00_0000_0000_0001,
                width: Some(200),
                height: Some(200),
            },
            SimilarItemInput {
                file_id: FileId(32),
                dhash: 0xFF00_0000_0000_0003,
                width: Some(100),
                height: Some(100),
            },
            SimilarItemInput {
                file_id: FileId(999),
                dhash: 0x0F0F_0F0F_0F0F_0F0F,
                width: Some(1000),
                height: Some(1000),
            },
        ];

        let clusters = SimilarService::cluster_by_hamming(&items, 2).unwrap();
        assert_eq!(clusters.len(), 2);
        // 3-member cluster first (anchor is highest-res member 31).
        assert_eq!(clusters[0].members.len(), 3);
        assert_eq!(clusters[0].anchor_id, FileId(31));
        // 2-member cluster second (anchor is highest-res member 10).
        assert_eq!(clusters[1].members.len(), 2);
        assert_eq!(clusters[1].anchor_id, FileId(10));
    }

    #[test]
    fn oversized_shared_band_returns_error_without_partial_groups() {
        let hashes: Vec<_> = (0..15_000u64).map(|v| v << 16).collect();
        for threshold in [3, 7] {
            assert!(cluster_hashes_exact(&hashes, threshold).is_err());
        }
    }

    #[test]
    fn copy_suffix_detection_handles_windows_and_chinese_patterns() {
        assert!(has_copy_suffix("2026/IMG_001 (1).JPG"));
        assert!(has_copy_suffix("2026\\IMG_001 - Copy.png"));
        assert!(has_copy_suffix("IMG_001_copy.webp"));
        assert!(has_copy_suffix("IMG_001 - 副本.jpg"));
        assert!(has_copy_suffix("IMG_001_副本.jpg"));
        assert!(!has_copy_suffix("2026/IMG_001 (raw).jpg"));
        assert!(!has_copy_suffix("2026/IMG_001 ().jpg"));
        assert!(!has_copy_suffix("2026/copyright.jpg"));
    }

    #[test]
    fn large_unique_hash_set_uses_bands_and_bk_tree_with_exact_parity() {
        let mut rng = Lcg(0xCAFE_BABE_1357_2468);
        let mut hashes = Vec::with_capacity(2_200);
        for _ in 0..200 {
            let center = rng.next_u64();
            hashes.push(center);
            for _ in 0..3 {
                let mut h = center;
                let flips = 1 + (rng.next_u64() % 11) as u32;
                for _ in 0..flips {
                    h ^= 1u64 << (rng.next_u64() % 64);
                }
                hashes.push(h);
            }
        }
        while hashes.len() < 2_200 {
            hashes.push(rng.next_u64());
        }
        for threshold in [3u32, 7, 10] {
            let expected = brute_force_components(&hashes, threshold);
            let actual = normalize_components(cluster_hashes_exact(&hashes, threshold).unwrap());
            assert_eq!(actual, expected, "large dispatch mismatch at d={threshold}");
        }
    }

    #[test]
    fn find_similar_from_index_round_trips_via_writer_cmd() {
        use albumen_db::{DbWriteCmd, DbWriterHandle, FileContents, IndexDb, ItemSearchMeta};
        use albumen_model::{
            ContentHash, DualTime, ImageFormat, ItemRecord, MediaEntry, MediaKind, Orientation,
            TimeSource,
        };
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("cache/index.db");
        let mut db = IndexDb::open(&db_path).unwrap().db;
        let vol = db
            .upsert_volume("vol-sim", "D:\\", Some("NTFS"), 1000, true)
            .unwrap();
        let ids = db
            .upsert_items(&[
                ItemRecord {
                    entry: MediaEntry {
                        id: FileId(0),
                        content_hash: Some(ContentHash([1u8; 32])),
                        volume_id: vol,
                        kind: MediaKind::Image,
                        time: DualTime {
                            local_wall_ms: 1000,
                            utc_sort_ms: 1000,
                            tz_offset_min: Some(0),
                            source: TimeSource::ExifWithOffset,
                        },
                        width: Some(4000),
                        height: Some(3000),
                        orientation: Orientation::IDENTITY,
                        status: FileStatus::Online,
                        is_cloud_placeholder: false,
                    },
                    rel_path: "2026/a.jpg".to_owned(),
                    file_size: 1000,
                    mtime_ns: 1_000_000_000,
                    format: ImageFormat::Jpeg,
                    grid_thumb: None,
                    preview_thumb: None,
                },
                ItemRecord {
                    entry: MediaEntry {
                        id: FileId(0),
                        content_hash: Some(ContentHash([2u8; 32])),
                        volume_id: vol,
                        kind: MediaKind::Image,
                        time: DualTime {
                            local_wall_ms: 1000,
                            utc_sort_ms: 1000,
                            tz_offset_min: Some(0),
                            source: TimeSource::ExifWithOffset,
                        },
                        width: Some(2000),
                        height: Some(1500),
                        orientation: Orientation::IDENTITY,
                        status: FileStatus::Online,
                        is_cloud_placeholder: false,
                    },
                    rel_path: "2026/a (1).jpg".to_owned(),
                    file_size: 900,
                    mtime_ns: 2_000_000_000,
                    format: ImageFormat::Jpeg,
                    grid_thumb: None,
                    preview_thumb: None,
                },
                ItemRecord {
                    entry: MediaEntry {
                        id: FileId(0),
                        content_hash: Some(ContentHash([3u8; 32])),
                        volume_id: vol,
                        kind: MediaKind::Image,
                        time: DualTime {
                            local_wall_ms: 1000,
                            utc_sort_ms: 1000,
                            tz_offset_min: Some(0),
                            source: TimeSource::ExifWithOffset,
                        },
                        width: Some(2000),
                        height: Some(1500),
                        orientation: Orientation::IDENTITY,
                        status: FileStatus::Online,
                        is_cloud_placeholder: false,
                    },
                    rel_path: "2026/other.jpg".to_owned(),
                    file_size: 900,
                    mtime_ns: 3_000_000_000,
                    format: ImageFormat::Jpeg,
                    grid_thumb: None,
                    preview_thumb: None,
                },
            ])
            .unwrap();

        let writer = DbWriterHandle::spawn(db).unwrap();
        // The first two differ in two bits.
        let hashes = [1 << 63, (1 << 63) | 0b11, 0x0FFF_FFFF_FFFF_FFFF];
        for (n, (&id, dhash)) in ids.iter().zip(hashes).enumerate() {
            let contents = FileContents {
                content_hash: ContentHash([n as u8 + 1; 32]),
                size: Some((100, 100)),
                orientation: Orientation::IDENTITY,
                time: None,
                dhash: Some(dhash),
                search: ItemSearchMeta::default(),
                grid_thumb: None,
                video: None,
                live_id: None,
                clip: None,
                status: FileStatus::Online,
            };
            writer
                .send(DbWriteCmd::StoreContents {
                    id,
                    contents: Box::new(contents),
                })
                .unwrap();
        }
        writer.shutdown().unwrap();

        let clusters = SimilarService::find_similar_from_index(&db_path, false, 4).unwrap();
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].recommended_keep_file_id, ids[0]);
        assert_eq!(clusters[0].members.len(), 2);
        assert_eq!(clusters[0].members[1].file_id, ids[1]);
        assert_eq!(clusters[0].members[1].distance_to_keep, 2);
    }
}
