use super::*;

// ---------------------------------------------------------------------------
// HNSW Insertion & Search Algorithms
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub(super) struct DistNode {
    pub(super) dist: f32,
    pub(super) id: u32,
}

impl PartialEq for DistNode {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.to_bits() == other.dist.to_bits()
    }
}
impl Eq for DistNode {}

/// Max-heap ordering (largest distance at top, used for bounded `ef` result set).
impl PartialOrd for DistNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for DistNode {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist.total_cmp(&other.dist).then_with(|| self.id.cmp(&other.id))
    }
}

/// Min-heap ordering (smallest distance at top, used for candidate exploration queue).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MinDistNode(pub(super) DistNode);

impl PartialOrd for MinDistNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MinDistNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.dist.total_cmp(&self.0.dist).then_with(|| other.0.id.cmp(&self.0.id))
    }
}

pub(super) fn load_node<R: KvRead>(txn: &R, db: SubDbHandle, id: u32, dims: usize) -> Result<PackedHnswNode> {
    let raw = txn
        .get(db, &node_key(id))?
        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing hnsw node {id}")))?;
    PackedHnswNode::decode(&raw, dims)
}

#[inline]
pub(super) fn load_node_raw<'a, R: KvRead>(txn: &'a R, db: SubDbHandle, id: u32) -> Result<KvBytes<'a>> {
    txn.get(db, &node_key(id))?.ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing hnsw node {id}")))
}

pub(super) fn greedy_search_layer<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    q: &PreparedQuery,
    mut curr_id: u32,
    mut curr_dist: f32,
    layer: usize,
) -> Result<(u32, f32)> {
    let dims = q.dims();
    loop {
        let node_raw = load_node_raw(txn, db, curr_id)?;
        let node = BorrowedHnswNode::decode(&node_raw, dims)?;
        let mut improved = false;
        for nid in node.layer_neighbors(layer) {
            let n_raw = load_node_raw(txn, db, nid)?;
            let n = BorrowedHnswNode::decode(&n_raw, dims)?;
            let d = cosine_distance_prepared_vs_quant_ref(q, n.vec);
            if d < curr_dist {
                curr_dist = d;
                curr_id = nid;
                improved = true;
            }
        }
        if !improved {
            return Ok((curr_id, curr_dist));
        }
    }
}

pub(super) fn search_layer_beam<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    q: &PreparedQuery,
    entry_id: u32,
    ef: usize,
    layer: usize,
) -> Result<Vec<DistNode>> {
    let dims = q.dims();
    let ef = ef.max(1);
    let ep_raw = load_node_raw(txn, db, entry_id)?;
    let ep_node = BorrowedHnswNode::decode(&ep_raw, dims)?;
    let ep_dist = cosine_distance_prepared_vs_quant_ref(q, ep_node.vec);

    let mut visited: FxHashSet<u32> = FxHashSet::default();
    visited.insert(entry_id);

    let mut candidates: BinaryHeap<MinDistNode> = BinaryHeap::new();
    let mut results: BinaryHeap<DistNode> = BinaryHeap::new();
    let ep = DistNode { dist: ep_dist, id: entry_id };
    candidates.push(MinDistNode(ep));
    results.push(ep);

    while let Some(MinDistNode(curr)) = candidates.pop() {
        let worst = results.peek().map_or(f32::INFINITY, |r| r.dist);
        if curr.dist > worst && results.len() >= ef {
            break;
        }
        let node_raw = load_node_raw(txn, db, curr.id)?;
        let node = BorrowedHnswNode::decode(&node_raw, dims)?;
        for nid in node.layer_neighbors(layer) {
            if !visited.insert(nid) {
                continue;
            }
            let n_raw = load_node_raw(txn, db, nid)?;
            let n = BorrowedHnswNode::decode(&n_raw, dims)?;
            let d = cosine_distance_prepared_vs_quant_ref(q, n.vec);
            let worst_now = results.peek().map_or(f32::INFINITY, |r| r.dist);
            if d < worst_now || results.len() < ef {
                let dn = DistNode { dist: d, id: nid };
                candidates.push(MinDistNode(dn));
                results.push(dn);
                if results.len() > ef {
                    results.pop();
                }
            }
        }
    }

    let mut out = results.into_vec();
    out.sort_by(|a, b| a.dist.total_cmp(&b.dist).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// Layer-0 HNSW beam search with **ACORN-style predicate-aware 2-hop expansion**, selectivity-adaptive
/// beam sizing, and inline tombstone & entity-dedup filtering:
/// - Traverses tombstoned and predicate-unmatched nodes transparently as graph bridges (bounded by
///   `max_visits`) AND performs bounded 2-hop Layer-0 expansion through unmatched/tombstoned nodes,
///   pre-filtering 2-hop neighbors by their 8-byte `EntityKey` header before touching vector bytes!
/// - Counts ONLY live, candidate-matching nodes (and, when `best_chunk_per_entity` is true, distinct
///   `EntityKey`s!) toward `ef` and `worst` termination so a single multi-chunk document can never
///   monopolize the HNSW beam!
#[inline]
pub(super) fn acorn_two_hop_caps(ef: usize, max_visits: usize) -> (usize, usize, usize) {
    let max_visits = max_visits.max(ef.saturating_mul(32)).max(4096);
    let max_two_hop = max_visits / 2;
    let max_two_hop_probes = max_visits.saturating_mul(2);
    (max_visits, max_two_hop, max_two_hop_probes)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_layer_beam_filtered<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    q: &PreparedQuery,
    entry_id: u32,
    ef: usize,
    max_visits: usize,
    allowed: Option<&FxHashSet<EntityKey>>,
    best_chunk_per_entity: bool,
    enable_two_hop: bool,
) -> Result<Vec<(EntityKey, u32, f32)>> {
    let ef = ef.max(1);
    let (max_visits, max_two_hop, max_two_hop_probes) = acorn_two_hop_caps(ef, max_visits);
    search_layer_beam_filtered_with_caps(
        txn,
        db,
        q,
        entry_id,
        ef,
        max_visits,
        max_two_hop,
        max_two_hop_probes,
        allowed,
        best_chunk_per_entity,
        enable_two_hop,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_layer_beam_filtered_with_caps<R: KvRead>(
    txn: &R,
    db: SubDbHandle,
    q: &PreparedQuery,
    entry_id: u32,
    ef: usize,
    max_visits: usize,
    max_two_hop: usize,
    max_two_hop_probes: usize,
    allowed: Option<&FxHashSet<EntityKey>>,
    best_chunk_per_entity: bool,
    enable_two_hop: bool,
) -> Result<Vec<(EntityKey, u32, f32)>> {
    let dims = q.dims();
    let ef = ef.max(1);

    let ep_raw = load_node_raw(txn, db, entry_id)?;
    let ep_node = BorrowedHnswNode::decode(&ep_raw, dims)?;
    let ep_dist = cosine_distance_prepared_vs_quant_ref(q, ep_node.vec);

    let mut visited: FxHashSet<u32> = FxHashSet::default();
    visited.insert(entry_id);

    let mut candidates: BinaryHeap<MinDistNode> = BinaryHeap::new();
    let mut results: BinaryHeap<DistNode> = BinaryHeap::new();
    let mut accepted: FxHashMap<u32, (EntityKey, u32, f32)> = FxHashMap::default();
    // When `best_chunk_per_entity` is true, tracks `(node_id, chunk_id, best_dist)` per distinct live EntityKey.
    let mut best_by_entity: FxHashMap<EntityKey, (u32, u32, f32)> = FxHashMap::default();

    let prune_stale_top = |results: &mut BinaryHeap<DistNode>,
                           accepted: &FxHashMap<u32, (EntityKey, u32, f32)>,
                           best_by_entity: &FxHashMap<EntityKey, (u32, u32, f32)>| {
        if !best_chunk_per_entity {
            return;
        }
        while let Some(top) = results.peek() {
            let is_current = accepted
                .get(&top.id)
                .and_then(|&(ek, _, _)| best_by_entity.get(&ek))
                .is_some_and(|&(best_id, _, _)| best_id == top.id);
            if is_current {
                break;
            }
            results.pop();
        }
    };

    let is_live = |node: &BorrowedHnswNode<'_>| -> Result<bool> {
        let Some(lm_raw) = txn.get(db, &live_map_key(node.entity, node.chunk))? else {
            return Ok(false);
        };
        let lm = LiveMapping::decode(&lm_raw)?;
        Ok(lm.vec_gen == node.vec_gen)
    };

    let admit_live_match = |nid: u32,
                            entity: EntityKey,
                            chunk: u32,
                            d: f32,
                            results: &mut BinaryHeap<DistNode>,
                            accepted: &mut FxHashMap<u32, (EntityKey, u32, f32)>,
                            best_by_entity: &mut FxHashMap<EntityKey, (u32, u32, f32)>| {
        let dn = DistNode { dist: d, id: nid };
        if best_chunk_per_entity {
            if let Some(&(prev_nid, prev_chunk, prev_dist)) = best_by_entity.get(&entity) {
                let better_tie = d.to_bits() == prev_dist.to_bits()
                    // At most one live node per `(entity, chunk)` exists in `TAG_LIVE_MAP`, so `chunk == prev_chunk` is unreachable.
                    // mutant-skip: replace < with <= in search_layer_beam_filtered_with_caps
                    && chunk < prev_chunk;
                if d < prev_dist || better_tie {
                    accepted.remove(&prev_nid);
                    accepted.insert(nid, (entity, chunk, d));
                    best_by_entity.insert(entity, (nid, chunk, d));
                    results.push(dn);
                }
            } else {
                accepted.insert(nid, (entity, chunk, d));
                best_by_entity.insert(entity, (nid, chunk, d));
                results.push(dn);
                if best_by_entity.len() > ef {
                    prune_stale_top(results, accepted, best_by_entity);
                    if let Some(evicted) = results.pop()
                        && let Some((ev_ek, _, _)) = accepted.remove(&evicted.id)
                    {
                        best_by_entity.remove(&ev_ek);
                    }
                }
            }
        } else {
            results.push(dn);
            accepted.insert(nid, (entity, chunk, d));
            if results.len() > ef
                && let Some(evicted) = results.pop()
            {
                accepted.remove(&evicted.id);
            }
        }
    };

    let ep = DistNode { dist: ep_dist, id: entry_id };
    candidates.push(MinDistNode(ep));
    if allowed.is_none_or(|set| set.contains(&ep_node.entity)) && is_live(&ep_node)? {
        admit_live_match(
            entry_id,
            ep_node.entity,
            ep_node.chunk,
            ep_dist,
            &mut results,
            &mut accepted,
            &mut best_by_entity,
        );
    }

    let mut two_hop_expansions = 0usize;
    let mut two_hop_probes = 0usize;

    while let Some(MinDistNode(curr)) = candidates.pop() {
        prune_stale_top(&mut results, &accepted, &best_by_entity);
        let result_count = if best_chunk_per_entity { best_by_entity.len() } else { results.len() };
        let worst = results.peek().map_or(f32::INFINITY, |r| r.dist);
        if result_count >= ef && curr.dist > worst {
            break;
        }
        if visited.len() >= max_visits {
            break;
        }
        let node_raw = load_node_raw(txn, db, curr.id)?;
        let node = BorrowedHnswNode::decode(&node_raw, dims)?;
        for nid in node.layer0_neighbors() {
            if !visited.insert(nid) {
                continue;
            }
            let n_raw = load_node_raw(txn, db, nid)?;
            let n = BorrowedHnswNode::decode(&n_raw, dims)?;
            let d = cosine_distance_prepared_vs_quant_ref(q, n.vec);
            prune_stale_top(&mut results, &accepted, &best_by_entity);
            let cur_count = if best_chunk_per_entity { best_by_entity.len() } else { results.len() };
            let worst_now = results.peek().map_or(f32::INFINITY, |r| r.dist);
            // mutant-skip: replace < with <= in search_layer_beam_filtered_with_caps
            // Beam tie-breaking on exact boundary `cur_count == ef` or `d == worst_now`; `admit_live_match` enforces `<= ef` and exact tie-breaking.
            let in_beam = cur_count < ef || d < worst_now;
            let pred_match = allowed.is_none_or(|set| set.contains(&n.entity));
            let live_match = pred_match && is_live(&n)?;

            if in_beam {
                candidates.push(MinDistNode(DistNode { dist: d, id: nid }));
                if live_match {
                    admit_live_match(nid, n.entity, n.chunk, d, &mut results, &mut accepted, &mut best_by_entity);
                }
            }

            // ACORN-style bounded 2-hop Layer-0 expansion: when a 1-hop neighbor is filtered out or
            // tombstoned under low effective selectivity, inspect its Layer-0 neighbors by 8-byte
            // `EntityKey` header first and score only predicate-matching 2-hop nodes so filtered
            // bridges never trap the beam in a local minimum!
            if enable_two_hop && !live_match && two_hop_expansions < max_two_hop {
                two_hop_expansions += 1;
                for nid2 in n.layer0_neighbors() {
                    if visited.len() >= max_visits || two_hop_probes >= max_two_hop_probes {
                        break;
                    }
                    if visited.contains(&nid2) {
                        continue;
                    }
                    two_hop_probes += 1;
                    let raw2 = txn
                        .get(db, &node_key(nid2))?
                        .ok_or_else(|| ElmdbError::new(ErrorCode::Corrupted, format!("missing hnsw node {nid2}")))?;
                    let ek2 = peek_node_entity(&raw2)?;
                    if allowed.is_some_and(|set| !set.contains(&ek2)) {
                        continue;
                    }
                    let n2 = BorrowedHnswNode::decode(&raw2, dims)?;
                    if !is_live(&n2)? {
                        continue;
                    }
                    visited.insert(nid2);
                    let d2 = cosine_distance_prepared_vs_quant_ref(q, n2.vec);
                    prune_stale_top(&mut results, &accepted, &best_by_entity);
                    let c2 = if best_chunk_per_entity { best_by_entity.len() } else { results.len() };
                    let w2 = results.peek().map_or(f32::INFINITY, |r| r.dist);
                    // mutant-skip: replace < with <= in search_layer_beam_filtered_with_caps
                    // Beam tie-breaking on exact boundary `c2 == ef` or `d2 == w2`; `admit_live_match` enforces `<= ef` and exact tie-breaking.
                    if c2 < ef || d2 < w2 {
                        candidates.push(MinDistNode(DistNode { dist: d2, id: nid2 }));
                        admit_live_match(
                            nid2,
                            n2.entity,
                            n2.chunk,
                            d2,
                            &mut results,
                            &mut accepted,
                            &mut best_by_entity,
                        );
                    }
                }
            }

            if visited.len() >= max_visits {
                break;
            }
        }
    }

    let mut out: Vec<(EntityKey, u32, f32)> = if best_chunk_per_entity {
        best_by_entity.into_iter().map(|(ek, (_, chunk, dist))| (ek, chunk, dist)).collect()
    } else {
        results.into_vec().into_iter().filter_map(|dn| accepted.get(&dn.id).copied()).collect()
    };
    out.sort_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.cmp(&b.0)).then_with(|| a.1.cmp(&b.1)));
    Ok(out)
}

// ---------------------------------------------------------------------------
// Generation-Safe Hybrid Vector Query (`search_near` + `search_like`)
// ---------------------------------------------------------------------------

/// Options controlling `search_near`.
#[derive(Debug, Clone, Copy)]
pub struct SearchNearOpts<'a> {
    pub top_k: usize,
    pub candidates: Option<&'a FxHashSet<EntityKey>>,
    pub best_chunk_per_entity: bool,
}

impl<'a> SearchNearOpts<'a> {
    pub fn new(top_k: usize) -> Self {
        Self { top_k, candidates: None, best_chunk_per_entity: true }
    }
}

/// Executes top-`k` cosine similarity search over a vector index with:
/// 1. Exact zero-copy F32 scan fallback when `candidates` has `<= 2048` entities or low-selectivity crossover
/// 2. Selectivity-adaptive ACORN-style HNSW beam search (with bounded 2-hop Layer-0 expansion through
///    predicate-unmatched / tombstoned nodes) + pre-rerank generation & tombstone filter via `TAG_LIVE_MAP`
/// 3. Exact zero-copy F32 scan over `TAG_PENDING` for 100% read-your-writes freshness before drain
/// 4. Exact zero-copy F32 cosine rerank of top candidates directly from `dbs.embeddings`
pub fn search_near<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    def: &IndexDef,
    db: SubDbHandle,
    query: &[f32],
    opts: SearchNearOpts<'_>,
) -> Result<Vec<VectorHit>> {
    let top_k = opts.top_k;
    let candidates = opts.candidates;
    let best_chunk_per_entity = opts.best_chunk_per_entity;
    if top_k == 0 {
        return Ok(Vec::new());
    }
    let meta = load_meta_or_init(txn, db, def)?;
    validate_vector(query, meta.dims)?;
    let dims = meta.dims as usize;
    let q = PreparedQuery::new(query);
    if !q.valid {
        return Ok(Vec::new());
    }

    // Fast path: tight predicate filter (`|allowed| <= 2048`) OR ultra-low selectivity where
    // 2-hop filtered HNSW visits would exceed scanning `allowed` directly!
    if let Some(allowed) = candidates
        && should_exact_scan(allowed.len(), meta.live_nodes)
    {
        return exact_scan_allowed(txn, dbs, db, def.id, &q, allowed, opts);
    }

    let rerank_k = match meta.quantization {
        Quantization::Sq4 => (top_k.saturating_mul(8)).max(96),
        Quantization::Sq8 | Quantization::F16 | Quantization::F32 => (top_k.saturating_mul(4)).max(64),
    };
    let (ef_eff, max_visits, enable_two_hop) =
        compute_filtered_ann_params(meta.live_nodes, meta.dead_nodes, candidates.map(FxHashSet::len), rerank_k);
    let mut pool: FxHashMap<(EntityKey, u32), f32> = FxHashMap::default();

    // 1. HNSW search with zero-copy borrowed nodes + ACORN 2-hop predicate/tombstone bridging!
    if let Some(ep_id) = meta.entry_point {
        let ep_raw = load_node_raw(txn, db, ep_id)?;
        let ep_node = BorrowedHnswNode::decode(&ep_raw, dims)?;
        let mut curr_id = ep_id;
        let mut curr_dist = cosine_distance_prepared_vs_quant_ref(&q, ep_node.vec);
        for l in (1..=meta.max_level as usize).rev() {
            let (nid, nd) = greedy_search_layer(txn, db, &q, curr_id, curr_dist, l)?;
            curr_id = nid;
            curr_dist = nd;
        }
        let beam = search_layer_beam_filtered(
            txn,
            db,
            &q,
            curr_id,
            ef_eff,
            max_visits,
            candidates,
            best_chunk_per_entity,
            enable_two_hop,
        )?;
        for (entity, chunk, dist) in beam {
            pool.entry((entity, chunk)).and_modify(|d| *d = d.min(dist)).or_insert(dist);
        }
    }

    // 2. Exact zero-copy F32 scan of `TAG_PENDING` upserts (100% read-your-writes before background drain!).
    let mut pending_exact: Vec<VectorHit> = Vec::new();
    {
        let mut cur = txn.cursor(db)?;
        let mut step = cur.seek_ge(&[TAG_PENDING])?;
        while let Some((k, v)) = step {
            if k.first() != Some(&TAG_PENDING) {
                break;
            }
            if k.len() != 13 {
                return Err(ElmdbError::new(ErrorCode::Corrupted, "corrupt pending key"));
            }
            let PendingUpsert(gen_id) = PendingUpsert::decode(&v)?;
            let ek = EntityKey::from_be_bytes(k[1..9].try_into().expect("8"));
            let chunk = u32::from_be_bytes(k[9..13].try_into().expect("4"));
            if candidates.is_none_or(|set| set.contains(&ek))
                && let Some(lm_raw) = txn.get(db, &live_map_key(ek, chunk))?
            {
                let lm = LiveMapping::decode(&lm_raw)?;
                if lm.vec_gen == gen_id
                    && let Some(emb_raw) = txn.get(dbs.embeddings, &primary_emb_key(def.id, ek, chunk))?
                {
                    let (emb_gen, body) = decode_primary_emb_ref(&emb_raw, dims)?;
                    if emb_gen == gen_id {
                        let sim = cosine_similarity_prepared_vs_f32_le(&q, body);
                        pending_exact.push(VectorHit { key: ek, chunk, score: sim });
                        // Remove from HNSW pool so we don't rerank twice.
                        pool.remove(&(ek, chunk));
                    }
                }
            }
            step = cur.next()?;
        }
    }

    // 3. Exact zero-copy F32 rerank of top `rerank_k` HNSW candidates directly from `dbs.embeddings`!
    // When `best_chunk_per_entity == true`, collapse to best chunk per entity BEFORE truncating to `rerank_k`
    // so a single multi-chunk document can never monopolize the rerank budget!
    let mut hnsw_cands: Vec<((EntityKey, u32), f32)> = if best_chunk_per_entity {
        let mut by_entity: FxHashMap<EntityKey, (u32, f32)> = FxHashMap::default();
        for ((ek, chunk), dist) in pool {
            by_entity
                .entry(ek)
                .and_modify(|(bc, bd)| {
                    if dist.total_cmp(bd).then_with(|| chunk.cmp(bc)).is_lt() {
                        *bc = chunk;
                        *bd = dist;
                    }
                })
                .or_insert((chunk, dist));
        }
        by_entity.into_iter().map(|(ek, (chunk, dist))| ((ek, chunk), dist)).collect()
    } else {
        pool.into_iter().collect()
    };
    hnsw_cands.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    hnsw_cands.truncate(rerank_k.max(ef_eff.min(128)));

    let mut reranked: Vec<VectorHit> = Vec::with_capacity(hnsw_cands.len() + pending_exact.len());
    for ((ek, chunk), _) in hnsw_cands {
        if let Some(emb_raw) = txn.get(dbs.embeddings, &primary_emb_key(def.id, ek, chunk))? {
            let (_, body) = decode_primary_emb_ref(&emb_raw, dims)?;
            let sim = cosine_similarity_prepared_vs_f32_le(&q, body);
            reranked.push(VectorHit { key: ek, chunk, score: sim });
        }
    }
    reranked.extend(pending_exact);

    finalize_hits(reranked, top_k, best_chunk_per_entity)
}

/// Finds entities most similar to an existing entity's primary embedding (chunk 0, excluding self).
pub fn search_like<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    def: &IndexDef,
    db: SubDbHandle,
    seed_entity: EntityKey,
    top_k: usize,
    candidates: Option<&FxHashSet<EntityKey>>,
) -> Result<Vec<VectorHit>> {
    if top_k == 0 {
        return Ok(Vec::new());
    }
    let meta = load_meta_or_init(txn, db, def)?;
    let Some(lm_raw) = txn.get(db, &live_map_key(seed_entity, 0))? else {
        return Ok(Vec::new());
    };
    let lm = LiveMapping::decode(&lm_raw)?;
    let Some(emb_raw) = txn.get(dbs.embeddings, &primary_emb_key(def.id, seed_entity, 0))? else {
        return Ok(Vec::new());
    };
    let (emb_gen, seed_vec) = decode_primary_emb(&emb_raw, meta.dims as usize)?;
    if emb_gen != lm.vec_gen {
        return Ok(Vec::new());
    }
    let mut hits = search_near(
        txn,
        dbs,
        def,
        db,
        &seed_vec,
        SearchNearOpts { top_k: top_k.saturating_add(1), candidates, best_chunk_per_entity: true },
    )?;
    hits.retain(|h| h.key != seed_entity);
    hits.truncate(top_k);
    Ok(hits)
}

pub(super) fn exact_scan_allowed<R: KvRead>(
    txn: &R,
    dbs: &SystemDbs,
    db: SubDbHandle,
    index_id: IndexId,
    q: &PreparedQuery,
    allowed: &FxHashSet<EntityKey>,
    opts: SearchNearOpts<'_>,
) -> Result<Vec<VectorHit>> {
    let dims = q.dims();
    let mut hits = Vec::new();
    let mut cur = txn.cursor(dbs.embeddings)?;
    for &ek in allowed {
        let mut prefix = [0u8; 12];
        prefix[0..4].copy_from_slice(&index_id.0.to_be_bytes());
        prefix[4..12].copy_from_slice(&ek.to_be_bytes());
        let mut step = cur.seek_ge(&prefix)?;
        while let Some((k, v)) = step {
            if k.len() != 16 || !k.starts_with(&prefix) {
                break;
            }
            let chunk = u32::from_be_bytes(k[12..16].try_into().expect("4"));
            if let Some(lm_raw) = txn.get(db, &live_map_key(ek, chunk))? {
                let lm = LiveMapping::decode(&lm_raw)?;
                let (emb_gen, body) = decode_primary_emb_ref(&v, dims)?;
                if emb_gen == lm.vec_gen {
                    let sim = cosine_similarity_prepared_vs_f32_le(q, body);
                    hits.push(VectorHit { key: ek, chunk, score: sim });
                }
            }
            step = cur.next()?;
        }
    }
    finalize_hits(hits, opts.top_k, opts.best_chunk_per_entity)
}

pub(super) fn finalize_hits(
    mut hits: Vec<VectorHit>,
    top_k: usize,
    best_chunk_per_entity: bool,
) -> Result<Vec<VectorHit>> {
    hits.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)).then_with(|| a.chunk.cmp(&b.chunk))
    });
    if best_chunk_per_entity {
        let mut seen: FxHashSet<EntityKey> = FxHashSet::default();
        hits.retain(|h| seen.insert(h.key));
    }
    hits.truncate(top_k);
    Ok(hits)
}

#[inline]
pub(super) fn should_exact_scan(allowed_len: usize, live_nodes: u64) -> bool {
    let total_live = live_nodes.max(1) as f64;
    let selectivity = (allowed_len as f64) / total_live;
    allowed_len <= EXACT_SCAN_THRESHOLD || (allowed_len <= 4096 && selectivity < 0.05)
}

#[inline]
pub(super) fn compute_filtered_ann_params(
    live_nodes: u64,
    dead_nodes: u64,
    cand_len: Option<usize>,
    rerank_k: usize,
) -> (usize, usize, bool) {
    let total_nodes = live_nodes.saturating_add(dead_nodes).max(1) as f64;
    let live_ratio = ((live_nodes.max(1) as f64) / total_nodes).clamp(0.01, 1.0);
    match cand_len {
        Some(allowed_len) => {
            let pred_s = ((allowed_len as f64) / (live_nodes.max(1) as f64)).clamp(0.001, 1.0);
            let s = (pred_s * live_ratio).clamp(0.001, 1.0);
            let ef_scaled = ((rerank_k as f64) / s.sqrt().max(0.25)).ceil() as usize;
            let ef_clamped = ef_scaled.clamp(rerank_k, 512);
            let visits_scaled = ((ef_clamped as f64) / s.max(0.02)).ceil() as usize;
            let visits_clamped = visits_scaled.clamp(ef_clamped.saturating_mul(32).max(4096), 32_768);
            (ef_clamped, visits_clamped, s < 0.35)
        }
        None => {
            let ef_scaled = ((rerank_k as f64) / live_ratio.sqrt().max(0.25)).ceil() as usize;
            let ef_clamped = ef_scaled.clamp(rerank_k, 512);
            let visits_scaled = ((ef_clamped as f64) / live_ratio.max(0.02)).ceil() as usize;
            let visits_clamped = visits_scaled.clamp(ef_clamped.saturating_mul(32).max(4096), 32_768);
            (ef_clamped, visits_clamped, live_ratio < 0.85)
        }
    }
}
