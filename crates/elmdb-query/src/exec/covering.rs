use super::*;

pub(super) fn field_decode_hint(kind: &FieldKind) -> Option<ValueDecodeHint> {
    if !kind.capabilities().ordered_value_key {
        return None;
    }
    match kind {
        FieldKind::Boolean => Some(ValueDecodeHint::Bool),
        FieldKind::Integer | FieldKind::Int64 => Some(ValueDecodeHint::Int),
        FieldKind::Timestamp => Some(ValueDecodeHint::Timestamp),
        FieldKind::Ref { .. } => Some(ValueDecodeHint::Ref),
        FieldKind::String | FieldKind::Enum(_) => Some(ValueDecodeHint::String),
        FieldKind::Number | FieldKind::Bytes | FieldKind::List(_) | FieldKind::Object | FieldKind::Any => None,
    }
}

/// Checks whether a matched compound `Value` index has any spillover entries in `TAG_LONG`
/// (or `TAG_WITHOUT`/`TAG_UNORDERED` when not all index columns are bound) while recording the
/// exact aux partition dependencies for watch soundness.
pub(super) fn index_has_aux_spillover<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    db: SubDbHandle,
    m: &CompoundIndexMatch,
) -> Result<bool> {
    // When every column of the index is bound by an exact `Eq` predicate whose combined encoded
    // payload fits in `TAG_MAIN` (verified by `compute_compound_bounds`), no matching row can live
    // in `TAG_LONG`, `TAG_WITHOUT`, or `TAG_UNORDERED`. Skip all aux scans and aux watch ranges.
    if m.eq_conjuncts.len() == m.index_fields.len() {
        return Ok(false);
    }
    // Always record ALL potentially relevant aux partitions BEFORE any early return so callers
    // that proceed to scan `TAG_WITHOUT`/`TAG_UNORDERED` (e.g. `eval_filter` General Path B)
    // never miss a watch invalidation dependency!
    ctx.recorder.record_subdb_range(m.index_id, value::RANGE_LONG.0, value::RANGE_LONG.1);
    if !m.binds_all_columns() {
        ctx.recorder.record_subdb_range(
            m.index_id,
            value::RANGE_WITHOUT_AND_UNORDERED.0,
            value::RANGE_WITHOUT_AND_UNORDERED.1,
        );
        value::has_any_aux_keys(ctx.txn, db)
    } else {
        value::has_long_keys(ctx.txn, db)
    }
}

#[inline]
pub(super) fn index_is_covering(def: &IndexDef) -> bool {
    matches!(&def.kind, IndexKind::Value { include, .. } if !include.is_empty())
}

pub(super) fn apply_preview_truncation(
    val: &mut CanonicalValue,
    fid: FieldId,
    preview_fields: &BTreeMap<FieldId, u16>,
) {
    if let Some(&max_bytes) = preview_fields.get(&fid)
        && let CanonicalValue::String(s) = val
    {
        let prefix_len = elmdb_projections::truncate_utf8_prefix(s, max_bytes as usize).len();
        s.truncate(prefix_len);
    }
}

/// Attempts to serve `TerminalSpec::Rows { fields, preview_fields }` via a covering `Value` index
/// scan, decoding requested key fields from `TAG_MAIN` keys and non-key `INCLUDE` fields from
/// inline-capped (`<= 900 B`) `TAG_MAIN` covering values, fetching from primary `dbs.entities` ONLY
/// for individual rows whose requested field was marked `Deferred` (`ReadFromPrimary`) or whose
/// preview was insufficient for `preview_fields`.
pub(super) fn try_covering_rows<R: KvRead>(
    ctx: &mut ExecCtx<'_, R>,
    input: &LogicalNode,
    fields: Option<&FieldMask>,
    preview_fields: &BTreeMap<FieldId, u16>,
) -> Result<Option<Vec<ProjectedRow>>> {
    if ctx.force_unoptimized {
        return Ok(None);
    }

    // Match either:
    // - `Filter(Source(Type))`
    // - `OrderSlice(Filter(Source(Type)), Field { locale: None }, after: None | Offset, limit)`
    // - `OrderSlice(Source(Type), Field { locale: None }, after: None | Offset | Field, limit)`
    let (type_id, conjuncts, order_field, order_dir, offset, keyset_after, limit) = match input {
        LogicalNode::Filter { input: src, expr } => {
            let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref() else {
                return Ok(None);
            };
            let mut cs = Vec::new();
            flatten_and(expr, &mut cs);
            (*type_id, cs, None, None, 0u64, None, None)
        }
        LogicalNode::OrderSlice {
            input: inner,
            order: OrderSpec::Field { field, dir, locale: None },
            after,
            limit,
        } => match (inner.as_ref(), after) {
            (LogicalNode::Filter { input: src, expr }, None | Some(Cursor::Offset(_))) => {
                let LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }) = src.as_ref() else {
                    return Ok(None);
                };
                let off = match after {
                    Some(Cursor::Offset(o)) => *o,
                    None | Some(Cursor::EntityKey(_) | Cursor::Score { .. } | Cursor::Field { .. }) => 0,
                };
                let mut cs = Vec::new();
                flatten_and(expr, &mut cs);
                (*type_id, cs, Some(*field), Some(*dir), off, None, *limit)
            }
            (
                LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }),
                None | Some(Cursor::Offset(_)),
            ) => {
                let off = match after {
                    Some(Cursor::Offset(o)) => *o,
                    None | Some(Cursor::EntityKey(_) | Cursor::Score { .. } | Cursor::Field { .. }) => 0,
                };
                (*type_id, Vec::new(), Some(*field), Some(*dir), off, None, *limit)
            }
            (
                LogicalNode::Source(SourceSpec::Type { type_id, include_trashed: false }),
                Some(Cursor::Field { value, key }),
            ) => {
                let ValueKeyClass::Indexed(enc_val) = value::encode_compound_values(&[value]) else {
                    return Ok(None);
                };
                (*type_id, Vec::new(), Some(*field), Some(*dir), 0u64, Some((enc_val, *key)), *limit)
            }
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    let cap = limit.unwrap_or(u64::MAX).min(usize::MAX as u64) as usize;
    let reverse = order_dir == Some(OrderDir::Desc);

    let Some(tdef) = ctx.schema.type_by_id(type_id) else {
        return Ok(None);
    };

    // Determine requested fields: explicit projection `Some(fm)`, or full row `None` ONLY when
    // no archived fields exist AND the selected index has covering `INCLUDE` metadata (carrying
    // `COVERING_FLAG_HAS_EXTRA` so persisted `row.extra` is never dropped across schema transitions
    // or `dump::load`).
    let (requested_fields, record_all_fields): (Vec<FieldId>, bool) = match fields {
        Some(fm) => (fm.iter(), false),
        None => {
            if tdef.fields().iter().any(|fd| fd.archived) {
                return Ok(None);
            }
            (tdef.fields().iter().map(|fd| fd.id).collect(), true)
        }
    };

    #[derive(Clone, Copy)]
    enum CoveringColSource {
        Key { col_idx: usize, hint: ValueDecodeHint },
        Include { inc_idx: usize },
    }
    type CoveringColPlan = Vec<(FieldId, CoveringColSource)>;

    let build_col_plan = |index_fields: &[FieldId], include: &[FieldId]| -> Option<CoveringColPlan> {
        if record_all_fields && include.is_empty() {
            return None;
        }
        let mut specs = Vec::with_capacity(requested_fields.len());
        for &fid in &requested_fields {
            if let Some(col_idx) = index_fields.iter().position(|&f| f == fid) {
                let fdef = tdef.field_by_id(fid)?;
                let hint = field_decode_hint(&fdef.kind)?;
                specs.push((fid, CoveringColSource::Key { col_idx, hint }));
            } else {
                let inc_idx = include.iter().position(|&f| f == fid)?;
                specs.push((fid, CoveringColSource::Include { inc_idx }));
            }
        }
        Some(specs)
    };

    // Resolve the best covering index: reuse `cached_strategy.order_plan` first when it already
    // covers the requested fields, otherwise scan all ready `Value` indexes (key + `include` columns)
    // BEFORE opening the sub-DB or probing aux spillover partitions.
    let mut defer_topk_record = false;
    let (index_id, db, index_name, col_plan, include_len, idx_preview, order_col_spec, byte_range) = if !conjuncts
        .is_empty()
    {
        struct BestCompoundCovering {
            score: crate::optimizer::CompoundMatchScore,
            store_ext_id: bool,
            include_len: usize,
            preview_field: Option<(FieldId, u16)>,
            matched: CompoundIndexMatch,
            plan: CoveringColPlan,
        }
        let cached_cov = ctx.cached_strategy.and_then(|s| match &s.order_plan {
            Some(OrderPlan::CompoundValueOrder(index_id)) => {
                let def = ctx.schema.index_by_id(*index_id)?;
                if def.type_id != type_id {
                    return None;
                }
                let IndexKind::Value { fields: idx_fields, store_ext_id, include, preview_field, .. } = &def.kind
                else {
                    return None;
                };
                let plan = build_col_plan(idx_fields, include)?;
                let (score, m) = match_compound_value_index_def(def, &conjuncts, order_field)?;
                if !m.covers_all_conjuncts(conjuncts.len()) || (order_field.is_some() && !m.order_aligned) {
                    return None;
                }
                Some(BestCompoundCovering {
                    score,
                    store_ext_id: *store_ext_id,
                    include_len: include.len(),
                    preview_field: *preview_field,
                    matched: m,
                    plan,
                })
            }
            _ => None,
        });
        let chosen = if let Some(c) = cached_cov
            && ctx.is_index_ready(c.matched.index_id)?
        {
            Some(c)
        } else {
            let mut best: Option<BestCompoundCovering> = None;
            for def in &ctx.schema.indexes {
                if def.type_id != type_id {
                    continue;
                }
                let IndexKind::Value { fields: idx_fields, store_ext_id, include, preview_field, .. } = &def.kind
                else {
                    continue;
                };
                let Some(plan) = build_col_plan(idx_fields, include) else {
                    continue;
                };
                let Some((score, m)) = match_compound_value_index_def(def, &conjuncts, order_field) else {
                    continue;
                };
                if !m.covers_all_conjuncts(conjuncts.len()) || (order_field.is_some() && !m.order_aligned) {
                    continue;
                }
                if !ctx.is_index_ready(def.id)? {
                    continue;
                }
                let inc_len = include.len();
                if best.as_ref().is_none_or(|b| {
                    (score, *store_ext_id, std::cmp::Reverse(inc_len))
                        > (b.score, b.store_ext_id, std::cmp::Reverse(b.include_len))
                }) {
                    best = Some(BestCompoundCovering {
                        score,
                        store_ext_id: *store_ext_id,
                        include_len: inc_len,
                        preview_field: *preview_field,
                        matched: m,
                        plan,
                    });
                }
            }
            best
        };
        let Some(BestCompoundCovering { matched: m, plan: col_plan, include_len, preview_field, .. }) = chosen else {
            return Ok(None);
        };
        let Some(db) = ctx.open_index_ro(m.index_id)? else {
            return Ok(None);
        };
        if index_has_aux_spillover(ctx, db, &m)? {
            return Ok(None);
        }
        let order_col_spec = order_field.and_then(|of| {
            let col_idx = m.index_fields.iter().position(|&f| f == of)?;
            let hint = field_decode_hint(&tdef.field_by_id(of)?.kind)?;
            Some((col_idx, hint))
        });
        (m.index_id, db, m.index_name, col_plan, include_len, preview_field, order_col_spec, m.byte_range)
    } else if let Some(of) = order_field {
        struct BestSingleCovering<'a> {
            idx: &'a IndexDef,
            plan: CoveringColPlan,
            store_ext_id: bool,
            include_len: usize,
            preview_field: Option<(FieldId, u16)>,
        }
        let cached_idx = ctx.cached_strategy.and_then(|s| match &s.order_plan {
            Some(OrderPlan::ValueIndexScan(index_id) | OrderPlan::ValueKeyset(index_id)) => {
                let idx = ctx.schema.index_by_id(*index_id)?;
                if idx.type_id != type_id {
                    return None;
                }
                let IndexKind::Value { fields: idx_fields, store_ext_id, include, preview_field, .. } = &idx.kind
                else {
                    return None;
                };
                if idx_fields.as_slice() != [of] {
                    return None;
                }
                let plan = build_col_plan(idx_fields, include)?;
                Some(BestSingleCovering {
                    idx,
                    plan,
                    store_ext_id: *store_ext_id,
                    include_len: include.len(),
                    preview_field: *preview_field,
                })
            }
            _ => None,
        });
        let chosen: Option<BestSingleCovering<'_>> = if let Some(c) = cached_idx
            && ctx.is_index_ready(c.idx.id)?
        {
            Some(c)
        } else {
            let mut best: Option<BestSingleCovering<'_>> = None;
            for idx in &ctx.schema.indexes {
                if idx.type_id != type_id {
                    continue;
                }
                let IndexKind::Value { fields: idx_fields, store_ext_id, include, preview_field, .. } = &idx.kind
                else {
                    continue;
                };
                if idx_fields.as_slice() != [of] {
                    continue;
                }
                let Some(plan) = build_col_plan(idx_fields, include) else {
                    continue;
                };
                if !ctx.is_index_ready(idx.id)? {
                    continue;
                }
                let inc_len = include.len();
                if best.as_ref().is_none_or(|b| {
                    (*store_ext_id, std::cmp::Reverse(inc_len)) > (b.store_ext_id, std::cmp::Reverse(b.include_len))
                }) {
                    best = Some(BestSingleCovering {
                        idx,
                        plan,
                        store_ext_id: *store_ext_id,
                        include_len: inc_len,
                        preview_field: *preview_field,
                    });
                }
            }
            best
        };
        let Some(BestSingleCovering { idx, plan: col_plan, include_len, preview_field, .. }) = chosen else {
            return Ok(None);
        };
        let Some(db) = ctx.open_index_ro(idx.id)? else {
            return Ok(None);
        };
        if value::has_any_aux_keys(ctx.txn, db)? {
            return Ok(None);
        }
        if offset == 0
            && keyset_after.is_none()
            && !ctx.recorder.is_noop()
            && limit.is_some()
            && cap > 0
            && cap <= TOP_K_HEAP_THRESHOLD
        {
            defer_topk_record = true;
        }
        let order_col_spec = tdef.field_by_id(of).and_then(|fd| field_decode_hint(&fd.kind)).map(|hint| (0usize, hint));
        (
            idx.id,
            db,
            idx.name.clone(),
            col_plan,
            include_len,
            preview_field,
            order_col_spec,
            Some((value::RANGE_MAIN.0.to_vec(), value::RANGE_MAIN.1.to_vec())),
        )
    } else {
        return Ok(None);
    };

    let Some((start_inc, end_exc)) = byte_range else {
        ctx.recorder.record_subdb_range(index_id, value::RANGE_MAIN.0, value::RANGE_MAIN.1);
        if order_field.is_some() {
            ctx.explain.order_pushdown = Some(index_name);
        }
        ctx.explain.pushed_filters.push("CoveringRows".to_string());
        return Ok(Some(Vec::new()));
    };
    if !defer_topk_record {
        if conjuncts.is_empty() && order_field.is_some() {
            // Unfiltered order scan without TopK watermark must cover all 4 partitions (`TAG_MAIN..=TAG_LONG`).
            ctx.recorder.record_subdb_range(index_id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
        } else {
            ctx.recorder.record_subdb_range(index_id, &start_inc, &end_exc);
        }
    }
    if cap == 0 {
        if order_field.is_some() {
            ctx.explain.order_pushdown = Some(index_name);
        }
        ctx.explain.pushed_filters.push("CoveringRows".to_string());
        return Ok(Some(Vec::new()));
    }

    let mut cur = match &keyset_after {
        Some((enc_val, after_key)) => ValueIndexChunkCursor::new_after_value(enc_val, *after_key, reverse),
        None => ValueIndexChunkCursor::new(start_inc, end_exc, reverse),
    };
    if offset > 0 {
        cur.skip_offset(ctx.txn, db, offset)?;
    }
    let mut wanted_slots = vec![false; include_len];
    for &(_, src) in &col_plan {
        if let CoveringColSource::Include { inc_idx } = src {
            wanted_slots[inc_idx] = true;
        }
    }
    let mut chunk: Vec<(EntityKey, Vec<u8>, Vec<u8>)> = Vec::with_capacity(BATCH_SIZE);
    let mut rows = Vec::new();
    let mut deferred_fetches: Vec<(EntityKey, usize, FieldMask, bool)> = Vec::new();
    // mutant-skip: replace < with <= in try_covering_rows
    // When `rows.len() == cap`, `want == 0` so `next_covered_raw(..., 0)` immediately returns `0` and breaks.
    while rows.len() < cap {
        ctx.check_cancel()?;
        chunk.clear();
        deferred_fetches.clear();
        let want = (cap - rows.len()).min(BATCH_SIZE);
        let n = cur.next_covered_raw(ctx.txn, db, want, &mut chunk)?;
        if n == 0 {
            break;
        }
        ctx.explain.batches_pulled += 1;
        for (ek, payload, raw_val) in chunk.drain(..) {
            if record_all_fields {
                ctx.recorder.record_point_entity_all_fields(ek);
            } else if let Some(fm) = fields {
                ctx.recorder.record_point_entity(ek, fm);
            }
            let (ext_id, row_type_id, trashed, has_extra, preview_trimmed, mut decoded_inc) = if include_len > 0 {
                let dec = value::decode_covering_value_projected(&raw_val, include_len, &wanted_slots)?;
                (dec.ext_id, type_id, false, dec.has_extra, dec.preview_trimmed, Some(dec.fields))
            } else if !raw_val.is_empty() {
                let ext = std::str::from_utf8(&raw_val)
                    .map_err(|_| ElmdbError::new(ErrorCode::Corrupted, "invalid utf8 in value index ext_id"))?
                    .to_owned();
                (ext, type_id, false, false, false, None)
            } else {
                let Some(hdr) = ctx.read_header_uncached(ek)? else {
                    continue;
                };
                let trashed = hdr.is_trashed();
                (hdr.ext_id, hdr.type_id, trashed, false, false, None)
            };
            ctx.explain.rows_scanned += 1;
            let mut proj_fields = BTreeMap::new();
            let mut deferred_mask = FieldMask::empty();
            for &(fid, src) in &col_plan {
                match src {
                    CoveringColSource::Key { col_idx, hint } => {
                        if let Some(mut val) = value::decode_compound_column(&payload, col_idx, hint)? {
                            apply_preview_truncation(&mut val, fid, preview_fields);
                            proj_fields.insert(fid, val);
                        }
                    }
                    CoveringColSource::Include { inc_idx } => {
                        if let Some(ref mut inc_vals) = decoded_inc {
                            match std::mem::replace(
                                &mut inc_vals[inc_idx],
                                elmdb_projections::CoveringFieldValue::Absent,
                            ) {
                                elmdb_projections::CoveringFieldValue::Absent => {}
                                elmdb_projections::CoveringFieldValue::Inline(mut v) => {
                                    apply_preview_truncation(&mut v, fid, preview_fields);
                                    proj_fields.insert(fid, v);
                                }
                                elmdb_projections::CoveringFieldValue::DeferredWithPreview(mut p) => {
                                    if let Some(&req_max_b) = preview_fields.get(&fid) {
                                        let can_serve_preview = p.len() >= req_max_b as usize
                                            || (!preview_trimmed
                                                && idx_preview
                                                    .is_some_and(|(pf, idx_max)| pf == fid && idx_max >= req_max_b));
                                        if can_serve_preview {
                                            let prefix_len =
                                                elmdb_projections::truncate_utf8_prefix(&p, req_max_b as usize).len();
                                            p.truncate(prefix_len);
                                            proj_fields.insert(fid, CanonicalValue::String(p));
                                        } else {
                                            deferred_mask.insert(fid);
                                        }
                                    } else {
                                        deferred_mask.insert(fid);
                                    }
                                }
                                elmdb_projections::CoveringFieldValue::Deferred => {
                                    deferred_mask.insert(fid);
                                }
                            }
                        }
                    }
                }
            }
            let row_bytes =
                64 + ext_id.len() + proj_fields.values().map(|v| 16 + estimate_value_bytes(v)).sum::<usize>();
            ctx.charge_heap(row_bytes)?;
            let row_idx = rows.len();
            rows.push(ProjectedRow {
                key: ek,
                id: ext_id,
                type_id: row_type_id,
                trashed,
                fields: proj_fields,
                extra: BTreeMap::new(),
            });
            let need_extra = record_all_fields && has_extra;
            if !deferred_mask.is_empty() || need_extra {
                deferred_fetches.push((ek, row_idx, deferred_mask, need_extra));
            }
        }
        // Fetch any `ReadFromPrimary` deferred fields or persisted `row.extra` in ascending
        // `EntityKey` order (0 fetches when all requested fields were inline and no `extra`!).
        if !deferred_fetches.is_empty() {
            deferred_fetches.sort_unstable_by_key(|(ek, _, _, _)| *ek);
            for (ek, row_idx, dmask, need_extra) in deferred_fetches.drain(..) {
                ctx.check_cancel()?;
                let mut extra_bytes = 0usize;
                if need_extra {
                    let full = read_packed_row(ctx.txn, &ctx.dbs, ek)?.ok_or_else(|| {
                        ElmdbError::new(
                            ErrorCode::Corrupted,
                            format!("covering index references missing primary entity {}", ek.0),
                        )
                    })?;
                    for (fid, mut val) in full.fields {
                        if dmask.contains(fid) {
                            apply_preview_truncation(&mut val, fid, preview_fields);
                            extra_bytes = extra_bytes.saturating_add(16 + estimate_value_bytes(&val));
                            rows[row_idx].fields.insert(fid, val);
                        }
                    }
                    for (k, v) in &full.extra {
                        extra_bytes = extra_bytes.saturating_add(24 + k.len() + estimate_value_bytes(v));
                    }
                    rows[row_idx].extra = full.extra;
                } else {
                    let partial = read_packed_row_projected(ctx.txn, &ctx.dbs, ek, |fid| dmask.contains(fid))?
                        .ok_or_else(|| {
                            ElmdbError::new(
                                ErrorCode::Corrupted,
                                format!("covering index references missing primary entity {}", ek.0),
                            )
                        })?;
                    for (fid, mut val) in partial.fields {
                        apply_preview_truncation(&mut val, fid, preview_fields);
                        extra_bytes = extra_bytes.saturating_add(16 + estimate_value_bytes(&val));
                        rows[row_idx].fields.insert(fid, val);
                    }
                }
                if extra_bytes > 0 {
                    ctx.charge_heap(extra_bytes)?;
                }
            }
        }
    }
    if let (Some(of), Some(last)) = (order_field, rows.last()) {
        if !preview_fields.contains_key(&of)
            && let Some(val) = last.fields.get(&of)
        {
            ctx.last_cursor_field_value = Some((last.key, of, val.clone()));
        } else if let Some((col_idx, hint)) = order_col_spec
            && let Some((last_ek, payload)) = cur.last_entry()
            && last_ek == last.key
            && let Some(val) = value::decode_compound_column(payload, col_idx, hint)?
        {
            ctx.last_cursor_field_value = Some((last.key, of, val));
        }
    }
    if defer_topk_record {
        if rows.len() == cap
            && let (Some(of), Some(dir), Some(last)) = (order_field, order_dir, rows.last())
        {
            let boundary_val = match &ctx.last_cursor_field_value {
                Some((k, f, v)) if *k == last.key && *f == of => v.clone(),
                _ => ctx.read_field(last.key, of)?.flatten().unwrap_or(CanonicalValue::Null),
            };
            ctx.recorder.record_topk_watermark(type_id, of, dir, &boundary_val, last.key);
        } else {
            ctx.recorder.record_subdb_range(index_id, value::RANGE_ALL_DATA.0, value::RANGE_ALL_DATA.1);
        }
    }
    if order_field.is_some() {
        ctx.explain.order_pushdown = Some(index_name);
    } else {
        rows.sort_by_key(|r| r.key);
    }
    ctx.explain.pushed_filters.push("CoveringRows".to_string());
    Ok(Some(rows))
}
