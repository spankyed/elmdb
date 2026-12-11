//! Clean-room elmdb v2 external protocol types (single source of truth for TypeScript `.d.ts` and JSON Schema).
//!
//! Every exported wire/JSON boundary type lives here with `#[derive(Serialize, Deserialize)]`.
//! Raw string-named queries (`QuerySpec`) and schemas (`Schema`) are parsed once into integer-ID
//! `LogicalPlan` / `CompiledSchema` at the boundary ("parse, don't validate").

use std::collections::BTreeMap;

use elmdb_engine::{
    Cardinality, CompiledSchema, EntityKey, FieldId, FieldKind, FieldMask, IndexId, IndexKind, OnDeletePolicy,
    RawEndpoint, RawField, RawFieldKind, RawIndex, RawIndexKind, RawRelation, RawSchema, RawType, RelKindId,
    SchemaDiff, StoredEdge, StoredRow,
};
use elmdb_projections::{BuildState, CheckReport as ProjCheckReport, IndexStatus as ProjIndexStatus};
use elmdb_query::{
    Cursor, EdgeDir, ExplainPlan, FilterExpr, FuseMethod, GraphAnalyzeSpec, LogicalNode, LogicalPlan, OrderDir,
    OrderSpec, QueryResult, ScoreSpec, SourceSpec, TerminalSpec, TraverseSpec,
};
use elmdb_wire::{CanonicalValue, ElmdbError, ErrorCode, Result};
#[cfg(feature = "codegen")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
#[cfg(feature = "codegen")]
use ts_rs::TS;

/// Canonical `$id` URL for elmdb v2's JSON Schema.
pub const SCHEMA_LANGUAGE: &str = "https://elmdb.dev/schema/2.json";

// ---------------------------------------------------------------------------
// Schema Protocol Types (TS + JSON Schema)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ProtocolOnDelete {
    #[default]
    Restrict,
    SetNull,
    AllowDangling,
}

impl From<ProtocolOnDelete> for OnDeletePolicy {
    fn from(p: ProtocolOnDelete) -> Self {
        match p {
            ProtocolOnDelete::Restrict => Self::Restrict,
            ProtocolOnDelete::SetNull => Self::SetNull,
            ProtocolOnDelete::AllowDangling => Self::AllowDangling,
        }
    }
}

impl From<OnDeletePolicy> for ProtocolOnDelete {
    fn from(p: OnDeletePolicy) -> Self {
        match p {
            OnDeletePolicy::Restrict => Self::Restrict,
            OnDeletePolicy::SetNull => Self::SetNull,
            OnDeletePolicy::AllowDangling => Self::AllowDangling,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum FieldSpec {
    String,
    Number,
    Integer,
    Int64,
    Boolean,
    Bytes,
    Timestamp,
    Enum {
        values: Vec<String>,
    },
    Ref {
        to: Vec<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<ProtocolOnDelete>", optional))]
        on_delete: ProtocolOnDelete,
    },
    List {
        of: Box<FieldSpec>,
    },
    Object,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FieldDefinition {
    #[serde(flatten)]
    pub kind: FieldSpec,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
    pub optional: bool,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum IndexDefinition {
    Value {
        fields: Vec<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        unique: bool,
        #[serde(default = "default_true")]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        store_ext_id: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        include: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "codegen", ts(optional))]
        preview_field: Option<(String, u16)>,
    },
    Order {
        field: String,
        locale: String,
        #[serde(default = "default_true")]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        store_ext_id: bool,
    },
    Text {
        fields: Vec<(String, u16)>,
    },
    Trigram {
        fields: Vec<String>,
    },
    Vector {
        fields: Vec<String>,
        dims: u32,
        #[serde(default = "default_vec_quant")]
        #[cfg_attr(feature = "codegen", ts(as = "Option<String>", optional))]
        quantization: String,
    },
    Rank {
        relations: Vec<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        weighted: bool,
    },
}

fn default_true() -> bool {
    true
}

fn default_vec_quant() -> String {
    "sq8".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TypeDefinition {
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<BTreeMap<String, FieldDefinition>>", optional))]
    pub fields: BTreeMap<String, FieldDefinition>,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<BTreeMap<String, IndexDefinition>>", optional))]
    pub indexes: BTreeMap<String, IndexDefinition>,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
    pub additional_fields: bool,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(optional))]
    pub short_code: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
    pub change_order: bool,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(optional))]
    pub declared_by: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ProtocolCardinality {
    #[default]
    ManyToMany,
    ManyToOne,
    OneToMany,
    OneToOne,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RelationEndpoint {
    pub source: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RelationDefinition {
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<ProtocolCardinality>", optional))]
    pub cardinality: ProtocolCardinality,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
    pub acyclic: bool,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
    pub weighted: bool,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<RelationEndpoint>>", optional))]
    pub endpoints: Vec<RelationEndpoint>,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(optional))]
    pub declared_by: Option<String>,
}

/// Top-level elmdb v2 schema definition (exported to TS & JSON Schema).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS, JsonSchema))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct Schema {
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "codegen", ts(optional))]
    pub dollar_schema: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<BTreeMap<String, TypeDefinition>>", optional))]
    pub types: BTreeMap<String, TypeDefinition>,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<BTreeMap<String, RelationDefinition>>", optional))]
    pub relations: BTreeMap<String, RelationDefinition>,
}

impl From<&FieldSpec> for RawFieldKind {
    fn from(s: &FieldSpec) -> Self {
        match s {
            FieldSpec::String => Self::String,
            FieldSpec::Number => Self::Number,
            FieldSpec::Integer => Self::Integer,
            FieldSpec::Int64 => Self::Int64,
            FieldSpec::Boolean => Self::Boolean,
            FieldSpec::Bytes => Self::Bytes,
            FieldSpec::Timestamp => Self::Timestamp,
            FieldSpec::Enum { values } => Self::Enum { values: values.clone() },
            FieldSpec::Ref { to, on_delete } => Self::Ref { to: to.clone(), on_delete: (*on_delete).into() },
            FieldSpec::List { of } => Self::List { of: Box::new(RawFieldKind::from(of.as_ref())) },
            FieldSpec::Object => Self::Object,
            FieldSpec::Any => Self::Any,
        }
    }
}

impl From<&Schema> for RawSchema {
    fn from(s: &Schema) -> Self {
        let mut types = BTreeMap::new();
        for (tname, tdef) in &s.types {
            let fields = tdef
                .fields
                .iter()
                .map(|(fnm, fdef)| {
                    (
                        fnm.clone(),
                        RawField { kind: (&fdef.kind).into(), optional: fdef.optional, nullable: fdef.nullable },
                    )
                })
                .collect();
            let indexes = tdef
                .indexes
                .iter()
                .map(|(inm, idef)| {
                    let kind = match idef {
                        IndexDefinition::Value { fields, unique, store_ext_id, include, preview_field } => {
                            RawIndexKind::Value {
                                fields: fields.clone(),
                                unique: *unique,
                                store_ext_id: *store_ext_id,
                                include: include.clone(),
                                preview_field: preview_field.clone(),
                            }
                        }
                        IndexDefinition::Order { field, locale, store_ext_id } => RawIndexKind::Order {
                            field: field.clone(),
                            locale: locale.clone(),
                            store_ext_id: *store_ext_id,
                        },
                        IndexDefinition::Text { fields } => RawIndexKind::Text { fields: fields.clone() },
                        IndexDefinition::Trigram { fields } => RawIndexKind::Trigram { fields: fields.clone() },
                        IndexDefinition::Vector { fields, dims, quantization } => RawIndexKind::Vector {
                            fields: fields.clone(),
                            dims: *dims,
                            quantization: quantization.clone(),
                        },
                        IndexDefinition::Rank { relations, weighted } => {
                            RawIndexKind::Rank { relations: relations.clone(), weighted: *weighted }
                        }
                    };
                    (inm.clone(), RawIndex { kind })
                })
                .collect();
            types.insert(
                tname.clone(),
                RawType {
                    fields,
                    indexes,
                    additional_fields: tdef.additional_fields,
                    short_code: tdef.short_code.clone(),
                    change_order: tdef.change_order,
                    declared_by: tdef.declared_by.clone(),
                },
            );
        }
        let mut relations = BTreeMap::new();
        for (rname, rdef) in &s.relations {
            relations.insert(
                rname.clone(),
                RawRelation {
                    cardinality: match rdef.cardinality {
                        ProtocolCardinality::ManyToMany => Cardinality::ManyToMany,
                        ProtocolCardinality::ManyToOne => Cardinality::ManyToOne,
                        ProtocolCardinality::OneToMany => Cardinality::OneToMany,
                        ProtocolCardinality::OneToOne => Cardinality::OneToOne,
                    },
                    acyclic: rdef.acyclic,
                    weighted: rdef.weighted,
                    endpoints: rdef
                        .endpoints
                        .iter()
                        .map(|e| RawEndpoint { source: e.source.clone(), target: e.target.clone() })
                        .collect(),
                    declared_by: rdef.declared_by.clone(),
                },
            );
        }
        RawSchema { types, relations }
    }
}

// ---------------------------------------------------------------------------
// Reports, Admin & Stats Protocol Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[serde(rename_all = "camelCase")]
pub struct RestoredReport {
    pub sequence: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct OpenReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "codegen", ts(optional, inline))]
    pub restored: Option<RestoredReport>,
}

/// Converts a compiled `CompiledSchema` back into a portable `RawSchema` (for `dump` and `getSchema`).
pub fn compiled_to_raw_schema(schema: &CompiledSchema) -> RawSchema {
    schema.to_raw_schema()
}

/// Converts a `CompiledSchema` into the canonical external `protocol::Schema` (camelCase JSON & TS contract).
/// When `include_archived` is `true`, archived types/fields/relations are included as well (used by lossless `dump`).
pub fn compiled_to_protocol_schema(schema: &CompiledSchema, include_archived: bool) -> Schema {
    let mut types = BTreeMap::new();
    for td in &schema.types {
        if td.archived && !include_archived {
            continue;
        }
        let mut fields = BTreeMap::new();
        for fd in td.fields() {
            if fd.archived && (!include_archived || fd.name.starts_with("__archived_")) {
                continue;
            }
            fields.insert(
                fd.name.clone(),
                FieldDefinition {
                    kind: field_kind_to_spec(schema, &fd.kind),
                    optional: fd.optional,
                    nullable: fd.nullable,
                },
            );
        }
        let mut indexes = BTreeMap::new();
        for idx in schema.indexes.iter().filter(|i| i.type_id == td.id) {
            let kind = match &idx.kind {
                IndexKind::Value { fields: fids, unique, store_ext_id, include, preview_field } => {
                    IndexDefinition::Value {
                        fields: fids.iter().filter_map(|fid| td.field_by_id(*fid).map(|f| f.name.clone())).collect(),
                        unique: *unique,
                        store_ext_id: *store_ext_id,
                        include: include
                            .iter()
                            .filter_map(|fid| td.field_by_id(*fid).map(|f| f.name.clone()))
                            .collect(),
                        preview_field: preview_field
                            .and_then(|(fid, max_b)| td.field_by_id(fid).map(|f| (f.name.clone(), max_b))),
                    }
                }
                IndexKind::Order { field, locale, store_ext_id } => IndexDefinition::Order {
                    field: td.field_by_id(*field).map(|f| f.name.clone()).unwrap_or_default(),
                    locale: locale.clone(),
                    store_ext_id: *store_ext_id,
                },
                IndexKind::Text { fields: fids } => IndexDefinition::Text {
                    fields: fids
                        .iter()
                        .filter_map(|(fid, w)| td.field_by_id(*fid).map(|f| (f.name.clone(), *w)))
                        .collect(),
                },
                IndexKind::Trigram { fields: fids } => IndexDefinition::Trigram {
                    fields: fids.iter().filter_map(|fid| td.field_by_id(*fid).map(|f| f.name.clone())).collect(),
                },
                IndexKind::Vector { fields: fids, dims, quantization } => IndexDefinition::Vector {
                    fields: fids.iter().filter_map(|fid| td.field_by_id(*fid).map(|f| f.name.clone())).collect(),
                    dims: *dims,
                    quantization: quantization.clone(),
                },
                IndexKind::Rank { relations: rids, weighted } => IndexDefinition::Rank {
                    relations: rids
                        .iter()
                        .filter_map(|rid| schema.relation_by_id(*rid).map(|r| r.name.clone()))
                        .collect(),
                    weighted: *weighted,
                },
            };
            indexes.insert(idx.name.clone(), kind);
        }
        types.insert(
            td.name.clone(),
            TypeDefinition {
                fields,
                indexes,
                additional_fields: td.additional_fields,
                short_code: td.short_code.clone(),
                change_order: td.change_order,
                declared_by: td.declared_by.clone(),
            },
        );
    }

    let mut relations = BTreeMap::new();
    for rd in &schema.relations {
        if rd.archived && !include_archived {
            continue;
        }
        let endpoints = rd
            .endpoints
            .iter()
            .filter_map(|(s, t)| {
                Some(RelationEndpoint {
                    source: schema.type_by_id(*s)?.name.clone(),
                    target: schema.type_by_id(*t)?.name.clone(),
                })
            })
            .collect();
        let cardinality = match rd.cardinality {
            Cardinality::ManyToMany => ProtocolCardinality::ManyToMany,
            Cardinality::ManyToOne => ProtocolCardinality::ManyToOne,
            Cardinality::OneToMany => ProtocolCardinality::OneToMany,
            Cardinality::OneToOne => ProtocolCardinality::OneToOne,
        };
        relations.insert(
            rd.name.clone(),
            RelationDefinition {
                cardinality,
                acyclic: rd.acyclic,
                weighted: rd.weighted,
                endpoints,
                declared_by: rd.declared_by.clone(),
            },
        );
    }

    Schema { dollar_schema: Some(SCHEMA_LANGUAGE.to_owned()), types, relations }
}

pub(crate) fn field_kind_to_spec(schema: &CompiledSchema, kind: &FieldKind) -> FieldSpec {
    match kind {
        FieldKind::String => FieldSpec::String,
        FieldKind::Number => FieldSpec::Number,
        FieldKind::Integer => FieldSpec::Integer,
        FieldKind::Int64 => FieldSpec::Int64,
        FieldKind::Boolean => FieldSpec::Boolean,
        FieldKind::Bytes => FieldSpec::Bytes,
        FieldKind::Timestamp => FieldSpec::Timestamp,
        FieldKind::Enum(values) => FieldSpec::Enum { values: values.clone() },
        FieldKind::Ref { to, on_delete } => FieldSpec::Ref {
            to: to.iter().filter_map(|tid| schema.type_by_id(*tid).map(|t| t.name.clone())).collect(),
            on_delete: (*on_delete).into(),
        },
        FieldKind::List(of) => FieldSpec::List { of: Box::new(field_kind_to_spec(schema, of)) },
        FieldKind::Object => FieldSpec::Object,
        FieldKind::Any => FieldSpec::Any,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct SchemaChange {
    pub epoch: u64,
    pub added_indexes: Vec<String>,
    pub removed_index_ids: Vec<u32>,
}

impl SchemaChange {
    pub fn from_diff(schema: &CompiledSchema, diff: &SchemaDiff) -> Self {
        Self {
            epoch: schema.epoch,
            added_indexes: diff
                .added_indexes
                .iter()
                .filter_map(|id| schema.index_by_id(*id).map(|i| i.name.clone()))
                .collect(),
            removed_index_ids: diff.removed_indexes.iter().map(|i| i.0).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct BatchResult {
    pub commit_seq: u64,
    pub txnid: u64,
    pub created_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct IndexStatus {
    pub name: String,
    pub type_name: String,
    pub state: String,
    pub built_up_to: Option<u64>,
    pub high_water: Option<u64>,
    pub error: Option<String>,
    pub pending_count: Option<u64>,
    pub tombstone_ratio: Option<f64>,
    pub rank_residual_l1: Option<f64>,
}

impl IndexStatus {
    pub fn from_proj(schema: &CompiledSchema, st: &ProjIndexStatus) -> Self {
        let type_name = schema
            .index_by_id(st.index_id)
            .and_then(|d| schema.type_by_id(d.type_id))
            .map(|t| t.name.clone())
            .unwrap_or_default();
        let (state, built_up_to, high_water, error) = match &st.state {
            BuildState::Ready => ("ready".to_owned(), None, None, None),
            BuildState::Building { built_up_to, high_water } => {
                ("building".to_owned(), Some(built_up_to.0), Some(high_water.0), None)
            }
            BuildState::Rebuilding { built_up_to, high_water } => {
                ("rebuilding".to_owned(), Some(built_up_to.0), Some(high_water.0), None)
            }
            BuildState::Degraded { message, .. } => ("degraded".to_owned(), None, None, Some(message.clone())),
            BuildState::Failed { message, .. } => ("failed".to_owned(), None, None, Some(message.clone())),
        };
        Self {
            name: st.name.clone(),
            type_name,
            state,
            built_up_to,
            high_water,
            error,
            pending_count: None,
            tombstone_ratio: None,
            rank_residual_l1: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct CheckReport {
    pub clean: bool,
    pub checked_indexes: usize,
    pub mismatches: Vec<String>,
}

impl CheckReport {
    pub fn is_clean(&self) -> bool {
        self.clean
    }

    pub fn from_proj(r: ProjCheckReport) -> Self {
        let clean = r.is_ok();
        let mismatches = r.mismatches.into_iter().map(|m| format!("{}: {}", m.index_name, m.detail)).collect();
        Self { clean, checked_indexes: r.checked_indexes, mismatches }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct DatabaseStats {
    pub schema_epoch: u64,
    pub commit_seq: u64,
    pub txnid: u64,
    pub type_counts: BTreeMap<String, u64>,
    pub index_count: usize,
    pub active_watches: usize,
    pub tier2_live_ranges: usize,
    pub tier2_slab_bytes: usize,
    pub plan_cache_hits: u64,
    pub plan_cache_misses: u64,
    pub map_size_bytes: u64,
    pub page_size_bytes: u64,
    pub hnsw_pending_count: u64,
    pub hnsw_tombstone_ratio: f64,
    pub rank_residual_l1: f64,
    pub freelist_pages: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct DumpReport {
    pub entities: u64,
    pub relations: u64,
    pub embeddings: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct WatchTick {
    pub due_ids: Vec<u64>,
    pub next_wake_delay_ms: Option<u64>,
    pub settled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub id: String,
    pub type_name: String,
    pub trashed: bool,
    #[cfg_attr(feature = "codegen", ts(type = "Record<string, unknown>"))]
    pub fields: BTreeMap<String, serde_json::Value>,
}

impl Row {
    pub fn from_stored(r: &StoredRow) -> Self {
        let fields = r.fields.iter().map(|(k, v)| (k.clone(), canonical_to_json(v))).collect();
        Self { id: r.id.clone(), type_name: r.type_name.clone(), trashed: r.trashed, fields }
    }

    /// Materializes a `StoredRow` into an external `Row`, resolving all `EntityRef`s via `resolve_key`.
    pub fn from_stored_resolved<F>(r: &StoredRow, resolve_key: &mut F) -> Result<Self>
    where
        F: FnMut(EntityKey) -> Result<String>,
    {
        CanonicalRow::from_stored_resolved(r, resolve_key).map(CanonicalRow::into_json)
    }
}

/// Lossless canonical row preserving `Timestamp`, `Bytes`, exact `i64` integers, and resolved `EntityRef`s
/// without ever converting `Bytes` into a JSON number array or collapsing `Timestamp` into an integer.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalRow {
    pub id: String,
    pub type_name: String,
    pub trashed: bool,
    pub fields: BTreeMap<String, CanonicalValue>,
}

impl CanonicalRow {
    pub fn from_stored_resolved<F>(r: &StoredRow, resolve_key: &mut F) -> Result<Self>
    where
        F: FnMut(EntityKey) -> Result<String>,
    {
        let mut fields = BTreeMap::new();
        for (k, v) in &r.fields {
            fields.insert(k.clone(), resolve_canonical_refs(v, resolve_key)?);
        }
        Ok(Self { id: r.id.clone(), type_name: r.type_name.clone(), trashed: r.trashed, fields })
    }

    pub fn into_json(self) -> Row {
        let fields = self.fields.into_iter().map(|(k, v)| (k, canonical_to_json(&v))).collect();
        Row { id: self.id, type_name: self.type_name, trashed: self.trashed, fields }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct RelationRow {
    pub rel_kind: String,
    pub source_id: String,
    pub target_id: String,
    pub weight: f64,
    #[cfg_attr(feature = "codegen", ts(type = "unknown | null"))]
    pub info: Option<serde_json::Value>,
}

impl RelationRow {
    pub fn from_stored(e: &StoredEdge, source_id: String, target_id: String) -> Self {
        Self {
            rel_kind: e.kind_name.clone(),
            source_id,
            target_id,
            weight: e.weight,
            info: e.info.as_ref().map(canonical_to_json),
        }
    }
}

/// Lossless canonical relation edge preserving `Timestamp`/`Bytes` in `info`.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalRelationRow {
    pub rel_kind: String,
    pub source_id: String,
    pub target_id: String,
    pub weight: f64,
    pub info: Option<CanonicalValue>,
}

impl CanonicalRelationRow {
    pub fn from_stored_resolved<F>(
        e: &StoredEdge,
        source_id: String,
        target_id: String,
        resolve_key: &mut F,
    ) -> Result<Self>
    where
        F: FnMut(EntityKey) -> Result<String>,
    {
        let info = e.info.as_ref().map(|v| resolve_canonical_refs(v, resolve_key)).transpose()?;
        Ok(Self { rel_kind: e.kind_name.clone(), source_id, target_id, weight: e.weight, info })
    }

    pub fn into_json(self) -> RelationRow {
        RelationRow {
            rel_kind: self.rel_kind,
            source_id: self.source_id,
            target_id: self.target_id,
            weight: self.weight,
            info: self.info.as_ref().map(canonical_to_json),
        }
    }
}

// ---------------------------------------------------------------------------
// Boundary Query Spec (string-named JSON -> parsed integer-ID `LogicalPlan`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum QuerySource {
    Type {
        type_name: String,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        include_trashed: bool,
    },
    Types {
        type_names: Vec<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        include_trashed: bool,
    },
    AllEntities {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        include_trashed: bool,
    },
    Ids {
        ids: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum QueryFilter {
    Eq {
        field: String,
        #[cfg_attr(feature = "codegen", ts(type = "unknown"))]
        value: serde_json::Value,
    },
    Ne {
        field: String,
        #[cfg_attr(feature = "codegen", ts(type = "unknown"))]
        value: serde_json::Value,
    },
    In {
        field: String,
        #[cfg_attr(feature = "codegen", ts(type = "Array<unknown>"))]
        values: Vec<serde_json::Value>,
    },
    Range {
        field: String,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional, type = "[unknown, boolean] | null"))]
        low: Option<(serde_json::Value, bool)>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional, type = "[unknown, boolean] | null"))]
        high: Option<(serde_json::Value, bool)>,
    },
    StartsWith {
        field: String,
        prefix: String,
    },
    Contains {
        field: String,
        needle: String,
    },
    Regex {
        field: String,
        pattern: String,
    },
    IsNull {
        field: String,
    },
    IsPresent {
        field: String,
    },
    HasLink {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
        dir: String,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        target_id: Option<String>,
    },
    And {
        filters: Vec<QueryFilter>,
    },
    Or {
        filters: Vec<QueryFilter>,
    },
    Not {
        filter: Box<QueryFilter>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum QueryScore {
    Bm25f {
        index: String,
        query: String,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        require_all: bool,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        prefix: bool,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        phrase: Option<Vec<String>>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        top_k: Option<usize>,
    },
    VectorNear {
        index: String,
        vector: Vec<f32>,
        top_k: usize,
    },
    VectorLike {
        index: String,
        seed_id: String,
        top_k: usize,
    },
    RankIndex {
        index: String,
    },
    FuzzyLabel {
        field: String,
        query: String,
        #[cfg_attr(feature = "codegen", ts(type = "0 | 1 | 2"))]
        max_distance: u8,
    },
    RecencyDecay {
        field: String,
        now_ms: i64,
        half_life_ms: f64,
    },
    Fuse {
        inputs: Vec<(QueryScore, f64)>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<String>", optional))]
        method: String,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        rrf_k: Option<f64>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum QueryStep {
    Filter {
        expr: QueryFilter,
    },
    Score {
        spec: QueryScore,
    },
    Hops {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
        dir: String,
        min_hops: u32,
        max_hops: u32,
    },
    ShortestPath {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
        dir: String,
        target_id: String,
        max_hops: u32,
    },
    Distinct,
    OrderSlice {
        by: String,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        field: Option<String>,
        dir: String,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        locale: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        after_cursor: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        after_id: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        after_score: Option<f64>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional, type = "unknown | null"))]
        after_value: Option<serde_json::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        offset: Option<u64>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        limit: Option<u64>,
    },
    GraphPpr {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        weighted: bool,
        seeds: Vec<(String, f64)>,
        damping: f64,
        iterations: u32,
        tolerance: f64,
    },
    GraphWeakComponents {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
    },
    GraphScc {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
    },
    GraphTopoSort {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
    },
    GraphLeiden {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        weighted: bool,
        resolution: f64,
        seed: u64,
        iterations: u32,
    },
    GraphJaccard {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
        dir: String,
        seed_id: String,
        top_k: usize,
    },
    GraphAdamicAdar {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
        dir: String,
        seed_id: String,
        top_k: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum QueryTerminal {
    Ids,
    Rows {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        fields: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        #[cfg_attr(feature = "codegen", ts(as = "Option<BTreeMap<String, u16>>", optional))]
        preview_fields: BTreeMap<String, u16>,
    },
    Hits {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(optional))]
        fields: Option<Vec<String>>,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        highlights: bool,
    },
    Count,
    Exists,
    Sum {
        field: String,
    },
    MinMax {
        field: String,
    },
    GroupBy {
        field: String,
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
        counts_only: bool,
    },
    Degrees {
        #[serde(default)]
        #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<String>>", optional))]
        rel_kinds: Vec<String>,
        dir: String,
    },
}

/// Complete string-named query specification sent across FFI / JSON boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct QuerySpec {
    pub source: QuerySource,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<Vec<QueryStep>>", optional))]
    pub steps: Vec<QueryStep>,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(optional))]
    pub terminal: Option<QueryTerminal>,
    #[serde(default)]
    #[cfg_attr(feature = "codegen", ts(as = "Option<bool>", optional))]
    pub explain: bool,
}

/// Single UTF-16 code-unit highlight span `(element_index, utf16_start, utf16_end)`.
pub type HighlightSpan = (u32, usize, usize);
/// Per-field UTF-16 search highlight spans map.
pub type SearchHighlights = BTreeMap<String, Vec<HighlightSpan>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    pub id: String,
    pub score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "codegen", ts(optional))]
    pub row: Option<Box<Row>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "codegen", ts(optional, type = "Record<string, Array<[number, number, number]>>"))]
    pub highlights: Option<Box<SearchHighlights>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum QueryAnswerBody {
    Ids {
        ids: Vec<String>,
    },
    Rows {
        rows: Vec<Row>,
    },
    Hits {
        hits: Vec<Hit>,
    },
    Count {
        count: u64,
    },
    Exists {
        exists: bool,
    },
    Sum {
        sum: f64,
    },
    MinMax {
        #[cfg_attr(feature = "codegen", ts(type = "unknown | null"))]
        min: Option<serde_json::Value>,
        #[cfg_attr(feature = "codegen", ts(type = "unknown | null"))]
        max: Option<serde_json::Value>,
    },
    GroupCounts {
        #[cfg_attr(feature = "codegen", ts(type = "Array<[unknown, number]>"))]
        groups: Vec<(serde_json::Value, u64)>,
    },
    Groups {
        #[cfg_attr(feature = "codegen", ts(type = "Array<[unknown, Array<string>]>"))]
        groups: Vec<(serde_json::Value, Vec<String>)>,
    },
    Degrees {
        degrees: Vec<(String, u64)>,
    },
    GraphGroups {
        groups: Vec<Vec<String>>,
    },
    GraphTopo {
        order: Vec<String>,
        cycles: u32,
    },
    GraphPpr {
        scores: Vec<Hit>,
        converged: bool,
        iterations: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(TS))]
#[cfg_attr(feature = "codegen", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct QueryAnswer {
    #[serde(flatten)]
    pub body: QueryAnswerBody,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "codegen", ts(type = "unknown | null"))]
    pub explain: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "codegen", ts(optional))]
    pub next_cursor: Option<String>,
}

/// Lossless query specification paired with positional canonical literal values
/// (populated by binary/N-API callers so `Date`/`Uint8Array`/`BigInt` never flatten through JSON).
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalQuerySpec {
    pub spec: QuerySpec,
    pub literals: Vec<CanonicalValue>,
}

impl CanonicalQuerySpec {
    pub fn from_json_spec(spec: QuerySpec) -> Self {
        Self { spec, literals: Vec::new() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalHit {
    pub id: String,
    pub score: f64,
    pub row: Option<Box<CanonicalRow>>,
    pub highlights: Option<Box<SearchHighlights>>,
}

impl CanonicalHit {
    pub fn into_json(self) -> Hit {
        Hit {
            id: self.id,
            score: self.score,
            row: self.row.map(|r| Box::new(r.into_json())),
            highlights: self.highlights,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CanonicalQueryAnswerBody {
    Ids { ids: Vec<String> },
    Rows { rows: Vec<CanonicalRow> },
    Hits { hits: Vec<CanonicalHit> },
    Count { count: u64 },
    Exists { exists: bool },
    Sum { sum: f64 },
    MinMax { min: Option<CanonicalValue>, max: Option<CanonicalValue> },
    GroupCounts { groups: Vec<(CanonicalValue, u64)> },
    Groups { groups: Vec<(CanonicalValue, Vec<String>)> },
    Degrees { degrees: Vec<(String, u64)> },
    GraphGroups { groups: Vec<Vec<String>> },
    GraphTopo { order: Vec<String>, cycles: u32 },
    GraphPpr { scores: Vec<CanonicalHit>, converged: bool, iterations: u32 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalQueryAnswer {
    pub body: CanonicalQueryAnswerBody,
    pub explain: Option<serde_json::Value>,
    pub next_cursor: Option<String>,
}

impl CanonicalQueryAnswer {
    pub fn into_json(self) -> QueryAnswer {
        let body = match self.body {
            CanonicalQueryAnswerBody::Ids { ids } => QueryAnswerBody::Ids { ids },
            CanonicalQueryAnswerBody::Rows { rows } => {
                QueryAnswerBody::Rows { rows: rows.into_iter().map(CanonicalRow::into_json).collect() }
            }
            CanonicalQueryAnswerBody::Hits { hits } => {
                QueryAnswerBody::Hits { hits: hits.into_iter().map(CanonicalHit::into_json).collect() }
            }
            CanonicalQueryAnswerBody::Count { count } => QueryAnswerBody::Count { count },
            CanonicalQueryAnswerBody::Exists { exists } => QueryAnswerBody::Exists { exists },
            CanonicalQueryAnswerBody::Sum { sum } => QueryAnswerBody::Sum { sum },
            CanonicalQueryAnswerBody::MinMax { min, max } => QueryAnswerBody::MinMax {
                min: min.as_ref().map(canonical_to_json),
                max: max.as_ref().map(canonical_to_json),
            },
            CanonicalQueryAnswerBody::GroupCounts { groups } => QueryAnswerBody::GroupCounts {
                groups: groups.into_iter().map(|(v, c)| (canonical_to_json(&v), c)).collect(),
            },
            CanonicalQueryAnswerBody::Groups { groups } => QueryAnswerBody::Groups {
                groups: groups.into_iter().map(|(v, ids)| (canonical_to_json(&v), ids)).collect(),
            },
            CanonicalQueryAnswerBody::Degrees { degrees } => QueryAnswerBody::Degrees { degrees },
            CanonicalQueryAnswerBody::GraphGroups { groups } => QueryAnswerBody::GraphGroups { groups },
            CanonicalQueryAnswerBody::GraphTopo { order, cycles } => QueryAnswerBody::GraphTopo { order, cycles },
            CanonicalQueryAnswerBody::GraphPpr { scores, converged, iterations } => QueryAnswerBody::GraphPpr {
                scores: scores.into_iter().map(CanonicalHit::into_json).collect(),
                converged,
                iterations,
            },
        };
        QueryAnswer { body, explain: self.explain, next_cursor: self.next_cursor }
    }

    /// Computes a deterministic 128-bit watch dedup digest directly over the canonical binary
    /// representation (`elmdb_wire::encode_value`) without ever serializing `Bytes` as JSON arrays
    /// and while distinguishing `Timestamp` from `Int` and `Bytes` from `Array`.
    pub fn watch_hash_128(&self) -> [u8; 16] {
        use sha2::{Digest, Sha256};

        fn hash_str(h: &mut Sha256, s: &str) {
            h.update((s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        fn hash_val(h: &mut Sha256, v: &CanonicalValue) {
            let mut buf = Vec::new();
            elmdb_wire::encode_value(v, &mut buf);
            h.update((buf.len() as u64).to_le_bytes());
            h.update(&buf);
        }
        fn hash_row(h: &mut Sha256, r: &CanonicalRow) {
            hash_str(h, &r.id);
            hash_str(h, &r.type_name);
            h.update([u8::from(r.trashed)]);
            h.update((r.fields.len() as u64).to_le_bytes());
            for (k, v) in &r.fields {
                hash_str(h, k);
                hash_val(h, v);
            }
        }
        fn hash_hit(h: &mut Sha256, hit: &CanonicalHit) {
            hash_str(h, &hit.id);
            let norm_score = if hit.score == 0.0 { 0.0f64 } else { hit.score };
            h.update(norm_score.to_bits().to_le_bytes());
            match &hit.row {
                None => h.update([0u8]),
                Some(r) => {
                    h.update([1u8]);
                    hash_row(h, r);
                }
            }
            match &hit.highlights {
                None => h.update([0u8]),
                Some(hl) => {
                    h.update([1u8]);
                    h.update((hl.len() as u64).to_le_bytes());
                    for (k, spans) in hl.as_ref() {
                        hash_str(h, k);
                        h.update((spans.len() as u64).to_le_bytes());
                        for &(el, s, e) in spans {
                            h.update(el.to_le_bytes());
                            h.update((s as u64).to_le_bytes());
                            h.update((e as u64).to_le_bytes());
                        }
                    }
                }
            }
        }

        let mut h = Sha256::new();
        h.update(b"elmdb-watch-canonical-v1");
        match &self.body {
            CanonicalQueryAnswerBody::Ids { ids } => {
                h.update([1u8]);
                h.update((ids.len() as u64).to_le_bytes());
                for id in ids {
                    hash_str(&mut h, id);
                }
            }
            CanonicalQueryAnswerBody::Rows { rows } => {
                h.update([2u8]);
                h.update((rows.len() as u64).to_le_bytes());
                for r in rows {
                    hash_row(&mut h, r);
                }
            }
            CanonicalQueryAnswerBody::Hits { hits } => {
                h.update([3u8]);
                h.update((hits.len() as u64).to_le_bytes());
                for hit in hits {
                    hash_hit(&mut h, hit);
                }
            }
            CanonicalQueryAnswerBody::Count { count } => {
                h.update([4u8]);
                h.update(count.to_le_bytes());
            }
            CanonicalQueryAnswerBody::Exists { exists } => {
                h.update([5u8]);
                h.update([u8::from(*exists)]);
            }
            CanonicalQueryAnswerBody::Sum { sum } => {
                h.update([6u8]);
                let s = if *sum == 0.0 { 0.0f64 } else { *sum };
                h.update(s.to_bits().to_le_bytes());
            }
            CanonicalQueryAnswerBody::MinMax { min, max } => {
                h.update([7u8]);
                match min {
                    None => h.update([0u8]),
                    Some(v) => {
                        h.update([1u8]);
                        hash_val(&mut h, v);
                    }
                }
                match max {
                    None => h.update([0u8]),
                    Some(v) => {
                        h.update([1u8]);
                        hash_val(&mut h, v);
                    }
                }
            }
            CanonicalQueryAnswerBody::GroupCounts { groups } => {
                h.update([8u8]);
                h.update((groups.len() as u64).to_le_bytes());
                for (v, c) in groups {
                    hash_val(&mut h, v);
                    h.update(c.to_le_bytes());
                }
            }
            CanonicalQueryAnswerBody::Groups { groups } => {
                h.update([9u8]);
                h.update((groups.len() as u64).to_le_bytes());
                for (v, ids) in groups {
                    hash_val(&mut h, v);
                    h.update((ids.len() as u64).to_le_bytes());
                    for id in ids {
                        hash_str(&mut h, id);
                    }
                }
            }
            CanonicalQueryAnswerBody::Degrees { degrees } => {
                h.update([10u8]);
                h.update((degrees.len() as u64).to_le_bytes());
                for (id, d) in degrees {
                    hash_str(&mut h, id);
                    h.update(d.to_le_bytes());
                }
            }
            CanonicalQueryAnswerBody::GraphGroups { groups } => {
                h.update([11u8]);
                h.update((groups.len() as u64).to_le_bytes());
                for g in groups {
                    h.update((g.len() as u64).to_le_bytes());
                    for id in g {
                        hash_str(&mut h, id);
                    }
                }
            }
            CanonicalQueryAnswerBody::GraphTopo { order, cycles } => {
                h.update([12u8]);
                h.update((order.len() as u64).to_le_bytes());
                for id in order {
                    hash_str(&mut h, id);
                }
                h.update(cycles.to_le_bytes());
            }
            CanonicalQueryAnswerBody::GraphPpr { scores, converged, iterations } => {
                h.update([13u8]);
                h.update([u8::from(*converged)]);
                h.update(iterations.to_le_bytes());
                h.update((scores.len() as u64).to_le_bytes());
                for hit in scores {
                    hash_hit(&mut h, hit);
                }
            }
        }
        match &self.next_cursor {
            None => h.update([0u8]),
            Some(c) => {
                h.update([1u8]);
                hash_str(&mut h, c);
            }
        }
        let full = h.finalize();
        let mut out = [0u8; 16];
        out.copy_from_slice(&full[..16]);
        out
    }
}

// ---------------------------------------------------------------------------
// Value & Plan Boundary Conversion Helpers ("Parse, don't validate")
// ---------------------------------------------------------------------------

pub fn json_to_canonical(v: &serde_json::Value) -> Result<CanonicalValue> {
    json_to_canonical_depth(v, 0)
}

fn json_to_canonical_depth(v: &serde_json::Value, depth: usize) -> Result<CanonicalValue> {
    if depth > elmdb_wire::MAX_VALUE_DEPTH {
        return Err(ElmdbError::new(
            ErrorCode::ValidationFailed,
            format!("JSON value nesting depth exceeds maximum {}", elmdb_wire::MAX_VALUE_DEPTH),
        ));
    }
    match v {
        serde_json::Value::Null => Ok(CanonicalValue::Null),
        serde_json::Value::Bool(b) => Ok(CanonicalValue::Bool(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(CanonicalValue::Int(i))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    Ok(CanonicalValue::Int(i))
                } else {
                    Ok(CanonicalValue::Float(u as f64))
                }
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(ElmdbError::new(ErrorCode::InvalidArgument, "non-finite float"));
                }
                Ok(CanonicalValue::Float(if f == 0.0 { 0.0 } else { f }))
            } else {
                Err(ElmdbError::new(ErrorCode::InvalidArgument, "unsupported JSON number"))
            }
        }
        serde_json::Value::String(s) => Ok(CanonicalValue::String(s.clone())),
        serde_json::Value::Array(xs) => {
            let mut out = Vec::with_capacity(xs.len());
            for x in xs {
                out.push(json_to_canonical_depth(x, depth + 1)?);
            }
            Ok(CanonicalValue::Array(out))
        }
        serde_json::Value::Object(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, val) in map {
                if k == "__proto__" {
                    return Err(ElmdbError::new(ErrorCode::ValidationFailed, "reserved key '__proto__'"));
                }
                out.push((k.clone(), json_to_canonical_depth(val, depth + 1)?));
            }
            CanonicalValue::object(out)
        }
    }
}

pub fn canonical_to_json(v: &CanonicalValue) -> serde_json::Value {
    match v {
        CanonicalValue::Null => serde_json::Value::Null,
        CanonicalValue::Bool(b) => serde_json::Value::Bool(*b),
        CanonicalValue::Int(i) => serde_json::Value::Number((*i).into()),
        CanonicalValue::Float(f) => {
            serde_json::Number::from_f64(*f).map_or(serde_json::Value::Null, serde_json::Value::Number)
        }
        CanonicalValue::Timestamp { ms, .. } => serde_json::Value::Number((*ms).into()),
        CanonicalValue::String(s) | CanonicalValue::DanglingRef(s) => serde_json::Value::String(s.clone()),
        CanonicalValue::EntityRef(k) => serde_json::Value::String(format!("__entity_key:{k}")),
        CanonicalValue::Bytes(b) => serde_json::Value::Array(b.iter().map(|x| serde_json::Value::from(*x)).collect()),
        CanonicalValue::Array(xs) => serde_json::Value::Array(xs.iter().map(canonical_to_json).collect()),
        CanonicalValue::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                out.insert(k.clone(), canonical_to_json(val));
            }
            serde_json::Value::Object(out)
        }
    }
}

pub fn parse_edge_dir(s: &str) -> Result<EdgeDir> {
    match s {
        "out" | "Out" => Ok(EdgeDir::Out),
        "in" | "In" => Ok(EdgeDir::In),
        "both" | "Both" => Ok(EdgeDir::Both),
        other => Err(ElmdbError::new(ErrorCode::InvalidArgument, format!("invalid edge dir '{other}'"))),
    }
}

fn parse_order_dir(s: &str) -> Result<OrderDir> {
    match s {
        "asc" | "Asc" => Ok(OrderDir::Asc),
        "desc" | "Desc" => Ok(OrderDir::Desc),
        other => Err(ElmdbError::new(ErrorCode::InvalidArgument, format!("invalid order dir '{other}'"))),
    }
}

fn resolve_rel_kinds(schema: &CompiledSchema, names: &[String]) -> Result<Vec<RelKindId>> {
    let mut out = Vec::with_capacity(names.len());
    for n in names {
        let def = schema
            .relation_by_name(n)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownRelation, format!("unknown relation '{n}'")))?;
        out.push(def.id);
    }
    Ok(out)
}

fn resolve_field_def<'a>(
    schema: &'a CompiledSchema,
    active_type: Option<elmdb_engine::TypeId>,
    field: &str,
) -> Result<(FieldId, &'a FieldKind)> {
    if let Some(tid) = active_type {
        let tdef = schema
            .type_by_id(tid)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownType, format!("unknown type id {}", tid.0)))?;
        let fdef = tdef.field_by_name(field).ok_or_else(|| {
            ElmdbError::new(ErrorCode::UnknownField, format!("unknown field '{field}' on type '{}'", tdef.name))
        })?;
        return Ok((fdef.id, &fdef.kind));
    }
    let mut found: Option<(FieldId, &'a FieldKind)> = None;
    for include_archived in [false, true] {
        for tdef in schema.types.iter().filter(|t| t.archived == include_archived) {
            if let Some(fdef) = tdef.field_by_name(field) {
                match found {
                    None => found = Some((fdef.id, &fdef.kind)),
                    Some((prev_id, prev_kind)) => {
                        if prev_id != fdef.id || prev_kind != &fdef.kind {
                            return Err(ElmdbError::new(
                                ErrorCode::InvalidArgument,
                                format!(
                                    "field '{field}' is ambiguous across types (different field IDs or kinds); scope the query to a single type"
                                ),
                            ));
                        }
                    }
                }
            }
        }
        if found.is_some() {
            break;
        }
    }
    found.ok_or_else(|| ElmdbError::new(ErrorCode::UnknownField, format!("unknown field '{field}'")))
}

fn resolve_field_id(
    schema: &CompiledSchema,
    active_type: Option<elmdb_engine::TypeId>,
    field: &str,
) -> Result<FieldId> {
    Ok(resolve_field_def(schema, active_type, field)?.0)
}

fn resolve_index_id(schema: &CompiledSchema, active_type: Option<elmdb_engine::TypeId>, name: &str) -> Result<IndexId> {
    if let Some(tid) = active_type {
        return schema
            .indexes
            .iter()
            .find(|i| i.type_id == tid && i.name == name)
            .map(|i| i.id)
            .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index '{name}'")));
    }
    let matches: Vec<IndexId> = schema.indexes.iter().filter(|i| i.name == name).map(|i| i.id).collect();
    match matches.as_slice() {
        [id] => Ok(*id),
        [] => Err(ElmdbError::new(ErrorCode::UnknownIndex, format!("unknown index '{name}'"))),
        _ => Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            format!("index '{name}' is ambiguous across types; scope the query to a single type"),
        )),
    }
}

fn json_as_whole_i64(v: &serde_json::Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f >= (i64::MIN as f64) && f < (i64::MAX as f64) {
        Some(f as i64)
    } else {
        None
    }
}

/// Coerces a JSON filter/cursor literal according to the target field's `FieldKind`
/// so queries on `Timestamp`, `Ref`, `Bytes`, and nested `List<...>` fields match stored `CanonicalValue`s cleanly.
fn coerce_json_for_field<F>(v: &serde_json::Value, kind: &FieldKind, resolve_ext_id: &mut F) -> Result<CanonicalValue>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    coerce_json_for_field_depth(v, kind, resolve_ext_id, 0)
}

fn coerce_json_for_field_depth<F>(
    v: &serde_json::Value,
    kind: &FieldKind,
    resolve_ext_id: &mut F,
    depth: usize,
) -> Result<CanonicalValue>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    if depth > elmdb_wire::MAX_VALUE_DEPTH {
        return Err(ElmdbError::new(
            ErrorCode::ValidationFailed,
            format!("value nesting exceeds max depth {}", elmdb_wire::MAX_VALUE_DEPTH),
        ));
    }
    if v.is_null() {
        return Ok(CanonicalValue::Null);
    }
    match kind {
        FieldKind::Integer | FieldKind::Int64 => {
            if let Some(i) = json_as_whole_i64(v) {
                return Ok(CanonicalValue::Int(i));
            }
            json_to_canonical_depth(v, depth)
        }
        FieldKind::Timestamp => {
            if let Some(ms) = json_as_whole_i64(v) {
                return Ok(CanonicalValue::Timestamp { ms, ns: 0 });
            }
            if let Some(obj) = v.as_object()
                && let Some(ms) = obj.get("ms").and_then(json_as_whole_i64)
            {
                let ns_raw = obj.get("ns").map_or(Some(0), json_as_whole_i64).ok_or_else(|| {
                    ElmdbError::new(ErrorCode::ValidationFailed, "timestamp ns must be a whole integer")
                })?;
                if !(0..1_000_000_000).contains(&ns_raw) {
                    return Err(ElmdbError::new(ErrorCode::ValidationFailed, "timestamp ns must be in 0..1e9"));
                }
                return Ok(CanonicalValue::Timestamp { ms, ns: ns_raw as u32 });
            }
            json_to_canonical_depth(v, depth)
        }
        FieldKind::Ref { .. } => {
            if let Some(ext_id) = v.as_str() {
                return match resolve_ext_id(ext_id)? {
                    Some(k) => Ok(CanonicalValue::EntityRef(k.0)),
                    None => Ok(CanonicalValue::DanglingRef(ext_id.to_owned())),
                };
            }
            json_to_canonical_depth(v, depth)
        }
        FieldKind::Bytes => {
            if let Some(arr) = v.as_array() {
                let mut bytes = Vec::with_capacity(arr.len());
                for item in arr {
                    let b = json_as_whole_i64(item).and_then(|n| u8::try_from(n).ok()).ok_or_else(|| {
                        ElmdbError::new(ErrorCode::ValidationFailed, "bytes filter elements must be 0..=255")
                    })?;
                    bytes.push(b);
                }
                return Ok(CanonicalValue::Bytes(bytes));
            }
            json_to_canonical_depth(v, depth)
        }
        FieldKind::List(elem_kind) => {
            if let Some(arr) = v.as_array() {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(coerce_json_for_field_depth(item, elem_kind, resolve_ext_id, depth + 1)?);
                }
                return Ok(CanonicalValue::Array(out));
            }
            json_to_canonical_depth(v, depth)
        }
        _ => json_to_canonical_depth(v, depth),
    }
}

/// Coerces a native `CanonicalValue` filter/cursor literal according to the target field's `FieldKind`.
/// Preserves `Timestamp`, `Bytes`, `Int`, `Float`, and nested values losslessly (including on `FieldKind::Any`),
/// while still supporting convenience coercions (`Int` -> `Timestamp` on `Timestamp` fields, `String` -> `EntityRef`
/// on `Ref` fields, `Array<u8>` -> `Bytes` on `Bytes` fields).
fn coerce_canonical_for_field<F>(v: &CanonicalValue, kind: &FieldKind, resolve_ext_id: &mut F) -> Result<CanonicalValue>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    coerce_canonical_for_field_depth(v, kind, resolve_ext_id, 0)
}

#[inline]
fn exact_f64_to_i64(f: f64) -> Option<i64> {
    (f.is_finite() && f.fract() == 0.0 && f >= (i64::MIN as f64) && f < (i64::MAX as f64)).then_some(f as i64)
}

fn coerce_canonical_for_field_depth<F>(
    v: &CanonicalValue,
    kind: &FieldKind,
    resolve_ext_id: &mut F,
    depth: usize,
) -> Result<CanonicalValue>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    if depth > elmdb_wire::MAX_VALUE_DEPTH {
        return Err(ElmdbError::new(
            ErrorCode::ValidationFailed,
            format!("value nesting exceeds max depth {}", elmdb_wire::MAX_VALUE_DEPTH),
        ));
    }
    if matches!(v, CanonicalValue::Null) {
        return Ok(CanonicalValue::Null);
    }
    match kind {
        FieldKind::Integer | FieldKind::Int64 => match v {
            CanonicalValue::Int(i) => Ok(CanonicalValue::Int(*i)),
            CanonicalValue::Float(f) => Ok(exact_f64_to_i64(*f).map_or_else(|| v.clone(), CanonicalValue::Int)),
            other => Ok(other.clone()),
        },
        FieldKind::Timestamp => match v {
            CanonicalValue::Timestamp { ms, ns } => Ok(CanonicalValue::Timestamp { ms: *ms, ns: *ns }),
            CanonicalValue::Int(ms) => Ok(CanonicalValue::Timestamp { ms: *ms, ns: 0 }),
            CanonicalValue::Float(f) => {
                Ok(exact_f64_to_i64(*f).map_or_else(|| v.clone(), |ms| CanonicalValue::Timestamp { ms, ns: 0 }))
            }
            CanonicalValue::Object(entries) => {
                if let Some(CanonicalValue::Int(ms)) = entries.iter().find_map(|(k, val)| (k == "ms").then_some(val)) {
                    let ns_raw = match entries.iter().find_map(|(k, val)| (k == "ns").then_some(val)) {
                        None => 0i64,
                        Some(CanonicalValue::Int(n)) => *n,
                        Some(_) => {
                            return Err(ElmdbError::new(
                                ErrorCode::ValidationFailed,
                                "timestamp ns must be a whole integer",
                            ));
                        }
                    };
                    if !(0..1_000_000_000).contains(&ns_raw) {
                        return Err(ElmdbError::new(ErrorCode::ValidationFailed, "timestamp ns must be in 0..1e9"));
                    }
                    return Ok(CanonicalValue::Timestamp { ms: *ms, ns: ns_raw as u32 });
                }
                Ok(v.clone())
            }
            other => Ok(other.clone()),
        },
        FieldKind::Ref { .. } => match v {
            CanonicalValue::String(ext_id) => match resolve_ext_id(ext_id)? {
                Some(k) => Ok(CanonicalValue::EntityRef(k.0)),
                None => Ok(CanonicalValue::DanglingRef(ext_id.clone())),
            },
            other => Ok(other.clone()),
        },
        FieldKind::Bytes => match v {
            CanonicalValue::Bytes(b) => Ok(CanonicalValue::Bytes(b.clone())),
            CanonicalValue::Array(arr) => {
                let mut bytes = Vec::with_capacity(arr.len());
                for item in arr {
                    let b = match item {
                        CanonicalValue::Int(n) => u8::try_from(*n).ok(),
                        _ => None,
                    }
                    .ok_or_else(|| {
                        ElmdbError::new(ErrorCode::ValidationFailed, "bytes filter elements must be 0..=255")
                    })?;
                    bytes.push(b);
                }
                Ok(CanonicalValue::Bytes(bytes))
            }
            other => Ok(other.clone()),
        },
        FieldKind::List(elem_kind) => match v {
            CanonicalValue::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(coerce_canonical_for_field_depth(item, elem_kind, resolve_ext_id, depth + 1)?);
                }
                Ok(CanonicalValue::Array(out))
            }
            other => Ok(other.clone()),
        },
        _ => Ok(v.clone()),
    }
}

struct LiteralCursor<'a> {
    literals: &'a [CanonicalValue],
    pos: usize,
}

impl<'a> LiteralCursor<'a> {
    fn new(literals: &'a [CanonicalValue]) -> Self {
        Self { literals, pos: 0 }
    }

    fn coerce<F>(
        &mut self,
        json_val: &serde_json::Value,
        kind: Option<&FieldKind>,
        resolve_ext_id: &mut F,
    ) -> Result<CanonicalValue>
    where
        F: FnMut(&str) -> Result<Option<EntityKey>>,
    {
        if !self.literals.is_empty() {
            let val = self
                .literals
                .get(self.pos)
                .ok_or_else(|| ElmdbError::new(ErrorCode::Internal, "canonical query literal count mismatch"))?;
            self.pos += 1;
            return match kind {
                Some(k) => coerce_canonical_for_field(val, k, resolve_ext_id),
                None => Ok(val.clone()),
            };
        }
        match kind {
            Some(k) => coerce_json_for_field(json_val, k, resolve_ext_id),
            None => json_to_canonical(json_val),
        }
    }

    fn skip_one(&mut self) -> Result<()> {
        if !self.literals.is_empty() {
            if self.pos >= self.literals.len() {
                return Err(ElmdbError::new(ErrorCode::Internal, "canonical query literal count mismatch"));
            }
            self.pos += 1;
        }
        Ok(())
    }

    fn finish(self) -> Result<()> {
        if !self.literals.is_empty() && self.pos != self.literals.len() {
            return Err(ElmdbError::new(ErrorCode::Internal, "unconsumed canonical query literals"));
        }
        Ok(())
    }
}

/// Parses a string-named `QuerySpec` into a typed integer-ID `LogicalPlan` once at the boundary!
pub fn compile_query_spec<F>(schema: &CompiledSchema, spec: &QuerySpec, resolve_ext_id: F) -> Result<LogicalPlan>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    compile_query_spec_with_literals(schema, spec, &[], resolve_ext_id)
}

/// Parses a `CanonicalQuerySpec` (preserving native `Date`/`Uint8Array`/`BigInt` literals)
/// into a typed integer-ID `LogicalPlan`.
pub fn compile_query_spec_canonical<F>(
    schema: &CompiledSchema,
    spec: &CanonicalQuerySpec,
    resolve_ext_id: F,
) -> Result<LogicalPlan>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    compile_query_spec_with_literals(schema, &spec.spec, &spec.literals, resolve_ext_id)
}

fn compile_query_spec_with_literals<F>(
    schema: &CompiledSchema,
    spec: &QuerySpec,
    literals: &[CanonicalValue],
    mut resolve_ext_id: F,
) -> Result<LogicalPlan>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    let mut lit = LiteralCursor::new(literals);
    let (mut active_type, mut node) = match &spec.source {
        QuerySource::Type { type_name, include_trashed } => {
            let td = schema
                .type_by_name_any(type_name)
                .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{type_name}'")))?;
            (Some(td.id), LogicalNode::Source(SourceSpec::Type { type_id: td.id, include_trashed: *include_trashed }))
        }
        QuerySource::Types { type_names, include_trashed } => {
            let mut tids = Vec::with_capacity(type_names.len());
            for tn in type_names {
                let td = schema
                    .type_by_name_any(tn)
                    .ok_or_else(|| ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{tn}'")))?;
                tids.push(td.id);
            }
            let single = if tids.len() == 1 { Some(tids[0]) } else { None };
            (single, LogicalNode::Source(SourceSpec::Types { type_ids: tids, include_trashed: *include_trashed }))
        }
        QuerySource::AllEntities { include_trashed } => {
            (None, LogicalNode::Source(SourceSpec::AllEntities { include_trashed: *include_trashed }))
        }
        QuerySource::Ids { ids } => {
            let mut keys = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(k) = resolve_ext_id(id)? {
                    keys.push(k);
                }
            }
            (None, LogicalNode::Source(SourceSpec::LiteralKeys(keys)))
        }
    };

    for step in &spec.steps {
        match step {
            QueryStep::Filter { expr } => {
                let compiled = compile_filter(schema, active_type, expr, &mut lit, &mut resolve_ext_id)?;
                node = LogicalNode::Filter { input: Box::new(node), expr: compiled };
            }
            QueryStep::Score { spec: score_spec } => {
                let compiled = compile_score(schema, active_type, score_spec, &mut resolve_ext_id)?;
                node = LogicalNode::Score { input: Box::new(node), spec: compiled };
            }
            QueryStep::Hops { rel_kinds, dir, min_hops, max_hops } => {
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                let d = parse_edge_dir(dir)?;
                active_type = None;
                node = LogicalNode::Traverse {
                    input: Box::new(node),
                    spec: TraverseSpec::Hops { rel_kinds: rks, dir: d, min_hops: *min_hops, max_hops: *max_hops },
                };
            }
            QueryStep::ShortestPath { rel_kinds, dir, target_id, max_hops } => {
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                let d = parse_edge_dir(dir)?;
                let target = resolve_ext_id(target_id)?.unwrap_or(EntityKey(0));
                active_type = None;
                node = LogicalNode::Traverse {
                    input: Box::new(node),
                    spec: TraverseSpec::ShortestPath { rel_kinds: rks, dir: d, target, max_hops: *max_hops },
                };
            }
            QueryStep::Distinct => {
                node = LogicalNode::Distinct { input: Box::new(node) };
            }
            QueryStep::OrderSlice {
                by,
                field,
                dir,
                locale,
                after_cursor,
                after_id,
                after_score,
                after_value,
                offset,
                limit,
            } => {
                let odir = parse_order_dir(dir)?;
                let mut order_field_kind: Option<&FieldKind> = None;
                let order = match by.as_str() {
                    "id" | "entityKey" => OrderSpec::EntityKey(odir),
                    "score" => OrderSpec::Score(odir),
                    "field" => {
                        let fname = field.as_deref().ok_or_else(|| {
                            ElmdbError::new(ErrorCode::InvalidArgument, "OrderSlice by='field' requires field")
                        })?;
                        let (fid, fkind) = resolve_field_def(schema, active_type, fname)?;
                        order_field_kind = Some(fkind);
                        OrderSpec::Field { field: fid, dir: odir, locale: locale.clone() }
                    }
                    other => {
                        return Err(ElmdbError::new(ErrorCode::InvalidArgument, format!("invalid order by '{other}'")));
                    }
                };
                if after_cursor.is_some() && (after_id.is_some() || after_score.is_some() || after_value.is_some()) {
                    return Err(ElmdbError::new(
                        ErrorCode::InvalidArgument,
                        "OrderSlice cannot combine afterCursor with afterId, afterScore, or afterValue",
                    ));
                }
                if offset.is_some()
                    && (after_cursor.is_some() || after_id.is_some() || after_score.is_some() || after_value.is_some())
                {
                    return Err(ElmdbError::new(
                        ErrorCode::InvalidArgument,
                        "OrderSlice cannot combine offset with afterCursor, afterId, afterScore, or afterValue",
                    ));
                }
                let mut consumed_after_value = false;
                let after = if let Some(off) = *offset {
                    if off > 0 { Some(Cursor::Offset(off)) } else { None }
                } else if let Some(token) = after_cursor {
                    let expected_hash = plan_cursor_fingerprint(&node, &order);
                    Some(decode_opaque_cursor(token, &expected_hash, &order)?)
                } else if let Some(aid) = after_id {
                    let key = resolve_ext_id(aid)?.ok_or_else(|| {
                        ElmdbError::new(ErrorCode::EntityNotFound, format!("cursor entity '{aid}' not found"))
                    })?;
                    match &order {
                        OrderSpec::EntityKey(_) => Some(Cursor::EntityKey(key)),
                        OrderSpec::Score(_) => {
                            let score = after_score.ok_or_else(|| {
                                ElmdbError::new(ErrorCode::InvalidArgument, "score cursor requires afterScore")
                            })?;
                            if !score.is_finite() {
                                return Err(ElmdbError::new(
                                    ErrorCode::InvalidArgument,
                                    "score cursor afterScore must be finite",
                                ));
                            }
                            Some(Cursor::Score { score, key })
                        }
                        OrderSpec::Field { .. } => {
                            let val = match after_value.as_ref() {
                                Some(v) => {
                                    consumed_after_value = true;
                                    lit.coerce(v, order_field_kind, &mut resolve_ext_id)?
                                }
                                None => CanonicalValue::Null,
                            };
                            Some(Cursor::Field { value: val, key })
                        }
                    }
                } else {
                    None
                };
                if after_value.is_some() && !consumed_after_value {
                    lit.skip_one()?;
                }
                node = LogicalNode::OrderSlice { input: Box::new(node), order, after, limit: *limit };
            }
            QueryStep::GraphPpr { rel_kinds, weighted, seeds, damping, iterations, tolerance } => {
                if *iterations > elmdb_query::graph::MAX_GRAPH_ITERATIONS {
                    return Err(ElmdbError::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "PPR iterations {iterations} exceeds maximum {}",
                            elmdb_query::graph::MAX_GRAPH_ITERATIONS
                        ),
                    ));
                }
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                let mut resolved_seeds = Vec::with_capacity(seeds.len());
                for (id, w) in seeds {
                    if let Some(k) = resolve_ext_id(id)? {
                        resolved_seeds.push((k, *w));
                    }
                }
                node = LogicalNode::GraphAnalyze {
                    input: Box::new(node),
                    spec: GraphAnalyzeSpec::Ppr {
                        rel_kinds: rks,
                        weighted: *weighted,
                        seeds: resolved_seeds,
                        damping: *damping,
                        iterations: *iterations,
                        tolerance: *tolerance,
                    },
                };
            }
            QueryStep::GraphWeakComponents { rel_kinds } => {
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                node = LogicalNode::GraphAnalyze {
                    input: Box::new(node),
                    spec: GraphAnalyzeSpec::WeakComponents { rel_kinds: rks },
                };
            }
            QueryStep::GraphScc { rel_kinds } => {
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                node =
                    LogicalNode::GraphAnalyze { input: Box::new(node), spec: GraphAnalyzeSpec::Scc { rel_kinds: rks } };
            }
            QueryStep::GraphTopoSort { rel_kinds } => {
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                node = LogicalNode::GraphAnalyze {
                    input: Box::new(node),
                    spec: GraphAnalyzeSpec::TopoSort { rel_kinds: rks },
                };
            }
            QueryStep::GraphLeiden { rel_kinds, weighted, resolution, seed, iterations } => {
                if *iterations > elmdb_query::graph::MAX_GRAPH_ITERATIONS {
                    return Err(ElmdbError::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "Leiden iterations {iterations} exceeds maximum {}",
                            elmdb_query::graph::MAX_GRAPH_ITERATIONS
                        ),
                    ));
                }
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                node = LogicalNode::GraphAnalyze {
                    input: Box::new(node),
                    spec: GraphAnalyzeSpec::Leiden {
                        rel_kinds: rks,
                        weighted: *weighted,
                        resolution: *resolution,
                        seed: *seed,
                        iterations: *iterations,
                    },
                };
            }
            QueryStep::GraphJaccard { rel_kinds, dir, seed_id, top_k } => {
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                let d = parse_edge_dir(dir)?;
                let seed = resolve_ext_id(seed_id)?.unwrap_or(EntityKey(0));
                node = LogicalNode::GraphAnalyze {
                    input: Box::new(node),
                    spec: GraphAnalyzeSpec::Jaccard { rel_kinds: rks, dir: d, seed, top_k: *top_k },
                };
            }
            QueryStep::GraphAdamicAdar { rel_kinds, dir, seed_id, top_k } => {
                let rks = resolve_rel_kinds(schema, rel_kinds)?;
                let d = parse_edge_dir(dir)?;
                let seed = resolve_ext_id(seed_id)?.unwrap_or(EntityKey(0));
                node = LogicalNode::GraphAnalyze {
                    input: Box::new(node),
                    spec: GraphAnalyzeSpec::AdamicAdar { rel_kinds: rks, dir: d, seed, top_k: *top_k },
                };
            }
        }
    }

    if let Some(term) = &spec.terminal {
        let terminal = match term {
            QueryTerminal::Ids => TerminalSpec::Ids,
            QueryTerminal::Rows { fields, preview_fields } => {
                let mut compiled_previews = BTreeMap::new();
                for (name, &max_bytes) in preview_fields {
                    if max_bytes == 0 {
                        return Err(ElmdbError::new(
                            ErrorCode::InvalidArgument,
                            format!("previewFields entry '{name}' maxBytes must be > 0"),
                        ));
                    }
                    let (fid, fkind) = resolve_field_def(schema, active_type, name)?;
                    if !matches!(fkind, FieldKind::String) {
                        return Err(ElmdbError::new(
                            ErrorCode::InvalidArgument,
                            format!("previewFields entry '{name}' must reference a String field"),
                        ));
                    }
                    compiled_previews.insert(fid, max_bytes);
                }
                let mask = match fields {
                    Some(names) => {
                        let mut fm = FieldMask::empty();
                        for n in names {
                            fm.insert(resolve_field_id(schema, active_type, n)?);
                        }
                        for &fid in compiled_previews.keys() {
                            fm.insert(fid);
                        }
                        Some(fm)
                    }
                    None => None,
                };
                TerminalSpec::Rows { fields: mask, preview_fields: compiled_previews }
            }
            QueryTerminal::Hits { fields, highlights } => {
                let mask = match fields {
                    Some(names) => {
                        let mut fm = FieldMask::empty();
                        for n in names {
                            fm.insert(resolve_field_id(schema, active_type, n)?);
                        }
                        Some(fm)
                    }
                    None => None,
                };
                TerminalSpec::Hits { fields: mask, highlights: *highlights }
            }
            QueryTerminal::Count => TerminalSpec::Count,
            QueryTerminal::Exists => TerminalSpec::Exists,
            QueryTerminal::Sum { field } => TerminalSpec::Sum(resolve_field_id(schema, active_type, field)?),
            QueryTerminal::MinMax { field } => TerminalSpec::MinMax(resolve_field_id(schema, active_type, field)?),
            QueryTerminal::GroupBy { field, counts_only } => TerminalSpec::GroupBy {
                field: resolve_field_id(schema, active_type, field)?,
                counts_only: *counts_only,
            },
            QueryTerminal::Degrees { rel_kinds, dir } => {
                TerminalSpec::Degrees { rel_kinds: resolve_rel_kinds(schema, rel_kinds)?, dir: parse_edge_dir(dir)? }
            }
        };
        node = LogicalNode::Terminal { input: Box::new(node), terminal };
    }

    lit.finish()?;
    Ok(LogicalPlan::new(node))
}

fn compile_filter<F>(
    schema: &CompiledSchema,
    active_type: Option<elmdb_engine::TypeId>,
    expr: &QueryFilter,
    lit: &mut LiteralCursor<'_>,
    resolve_ext_id: &mut F,
) -> Result<FilterExpr>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    Ok(match expr {
        QueryFilter::Eq { field, value } => {
            let (fid, fkind) = resolve_field_def(schema, active_type, field)?;
            FilterExpr::Eq(fid, lit.coerce(value, Some(fkind), resolve_ext_id)?)
        }
        QueryFilter::Ne { field, value } => {
            let (fid, fkind) = resolve_field_def(schema, active_type, field)?;
            FilterExpr::Ne(fid, lit.coerce(value, Some(fkind), resolve_ext_id)?)
        }
        QueryFilter::In { field, values } => {
            let (fid, fkind) = resolve_field_def(schema, active_type, field)?;
            let mut vs = Vec::with_capacity(values.len());
            for v in values {
                vs.push(lit.coerce(v, Some(fkind), resolve_ext_id)?);
            }
            FilterExpr::In(fid, vs)
        }
        QueryFilter::Range { field, low, high } => {
            let (fid, fkind) = resolve_field_def(schema, active_type, field)?;
            FilterExpr::Range {
                field: fid,
                low: match low {
                    Some((v, inc)) => Some((lit.coerce(v, Some(fkind), resolve_ext_id)?, *inc)),
                    None => None,
                },
                high: match high {
                    Some((v, inc)) => Some((lit.coerce(v, Some(fkind), resolve_ext_id)?, *inc)),
                    None => None,
                },
            }
        }
        QueryFilter::StartsWith { field, prefix } => {
            FilterExpr::StartsWith(resolve_field_id(schema, active_type, field)?, prefix.clone())
        }
        QueryFilter::Contains { field, needle } => {
            FilterExpr::Contains(resolve_field_id(schema, active_type, field)?, needle.clone())
        }
        QueryFilter::Regex { field, pattern } => {
            FilterExpr::Regex(resolve_field_id(schema, active_type, field)?, pattern.clone())
        }
        QueryFilter::IsNull { field } => FilterExpr::IsNull(resolve_field_id(schema, active_type, field)?),
        QueryFilter::IsPresent { field } => FilterExpr::IsPresent(resolve_field_id(schema, active_type, field)?),
        QueryFilter::HasLink { rel_kinds, dir, target_id } => {
            let target = match target_id {
                Some(id) => Some(resolve_ext_id(id)?.unwrap_or(EntityKey(0))),
                None => None,
            };
            FilterExpr::HasLink { rel_kinds: resolve_rel_kinds(schema, rel_kinds)?, dir: parse_edge_dir(dir)?, target }
        }
        QueryFilter::And { filters } => {
            let mut out = Vec::with_capacity(filters.len());
            for f in filters {
                out.push(compile_filter(schema, active_type, f, lit, resolve_ext_id)?);
            }
            FilterExpr::And(out)
        }
        QueryFilter::Or { filters } => {
            let mut out = Vec::with_capacity(filters.len());
            for f in filters {
                out.push(compile_filter(schema, active_type, f, lit, resolve_ext_id)?);
            }
            FilterExpr::Or(out)
        }
        QueryFilter::Not { filter } => {
            FilterExpr::Not(Box::new(compile_filter(schema, active_type, filter, lit, resolve_ext_id)?))
        }
    })
}

fn compile_score<F>(
    schema: &CompiledSchema,
    active_type: Option<elmdb_engine::TypeId>,
    spec: &QueryScore,
    resolve_ext_id: &mut F,
) -> Result<ScoreSpec>
where
    F: FnMut(&str) -> Result<Option<EntityKey>>,
{
    Ok(match spec {
        QueryScore::Bm25f { index, query, require_all, prefix, phrase, top_k } => ScoreSpec::Bm25f {
            index_id: resolve_index_id(schema, active_type, index)?,
            query: query.clone(),
            require_all: *require_all,
            prefix: *prefix,
            phrase: phrase.clone(),
            top_k: *top_k,
        },
        QueryScore::VectorNear { index, vector, top_k } => ScoreSpec::VectorNear {
            index_id: resolve_index_id(schema, active_type, index)?,
            vector: vector.clone(),
            top_k: *top_k,
        },
        QueryScore::VectorLike { index, seed_id, top_k } => ScoreSpec::VectorLike {
            index_id: resolve_index_id(schema, active_type, index)?,
            seed: resolve_ext_id(seed_id)?.unwrap_or(EntityKey(0)),
            top_k: *top_k,
        },
        QueryScore::RankIndex { index } => {
            ScoreSpec::RankIndex { index_id: resolve_index_id(schema, active_type, index)? }
        }
        QueryScore::FuzzyLabel { field, query, max_distance } => {
            if *max_distance > 2 {
                return Err(ElmdbError::new(
                    ErrorCode::InvalidArgument,
                    format!("fuzzyLabel maxDistance must be 0, 1, or 2 (got {max_distance})"),
                ));
            }
            ScoreSpec::FuzzyLabel {
                field: resolve_field_id(schema, active_type, field)?,
                query: query.clone(),
                max_distance: *max_distance,
            }
        }
        QueryScore::RecencyDecay { field, now_ms, half_life_ms } => ScoreSpec::RecencyDecay {
            field: resolve_field_id(schema, active_type, field)?,
            now_ms: *now_ms,
            half_life_ms: *half_life_ms,
        },
        QueryScore::Fuse { inputs, method, rrf_k } => {
            let mut compiled = Vec::with_capacity(inputs.len());
            for (sub, w) in inputs {
                compiled.push((compile_score(schema, active_type, sub, resolve_ext_id)?, *w));
            }
            let fuse_method = match method.as_str() {
                "" | "rrf" | "Rrf" => FuseMethod::Rrf { k: rrf_k.unwrap_or(60.0) },
                "linear" | "linearNormalized" | "LinearNormalized" => FuseMethod::LinearNormalized,
                other => {
                    return Err(ElmdbError::new(ErrorCode::InvalidArgument, format!("invalid fuse method '{other}'")));
                }
            };
            ScoreSpec::Fuse { inputs: compiled, method: fuse_method }
        }
    })
}

const OPAQUE_CURSOR_PREFIX: &str = "ec1:";
const CURSOR_KIND_ENTITY_KEY: u8 = 1;
const CURSOR_KIND_SCORE: u8 = 2;
const CURSOR_KIND_FIELD: u8 = 3;
const CURSOR_KIND_OFFSET: u8 = 4;

fn plan_cursor_fingerprint(input: &LogicalNode, order: &OrderSpec) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"elmdb-cursor-v1");
    h.update(format!("{input:?}").as_bytes());
    h.update(b"\x00");
    h.update(format!("{order:?}").as_bytes());
    let digest = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn encode_opaque_cursor(plan_hash: &[u8; 16], cursor: &Cursor) -> String {
    let mut raw = Vec::with_capacity(48);
    raw.extend_from_slice(plan_hash);
    match cursor {
        Cursor::EntityKey(k) => {
            raw.push(CURSOR_KIND_ENTITY_KEY);
            raw.extend_from_slice(&k.0.to_le_bytes());
        }
        Cursor::Score { score, key } => {
            raw.push(CURSOR_KIND_SCORE);
            raw.extend_from_slice(&key.0.to_le_bytes());
            raw.extend_from_slice(&score.to_bits().to_le_bytes());
        }
        Cursor::Field { value, key } => {
            raw.push(CURSOR_KIND_FIELD);
            raw.extend_from_slice(&key.0.to_le_bytes());
            elmdb_wire::encode_value(value, &mut raw);
        }
        Cursor::Offset(off) => {
            raw.push(CURSOR_KIND_OFFSET);
            raw.extend_from_slice(&off.to_le_bytes());
        }
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(OPAQUE_CURSOR_PREFIX.len() + raw.len() * 2);
    out.push_str(OPAQUE_CURSOR_PREFIX);
    for b in raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn decode_hex_cursor(hex: &str) -> Result<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "malformed cursor encoding"));
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| ElmdbError::new(ErrorCode::InvalidArgument, "malformed cursor hex"))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| ElmdbError::new(ErrorCode::InvalidArgument, "malformed cursor hex"))?;
        out.push(((hi * 16) + lo) as u8);
    }
    Ok(out)
}

fn decode_opaque_cursor(token: &str, expected_plan_hash: &[u8; 16], expected_order: &OrderSpec) -> Result<Cursor> {
    let Some(hex) = token.strip_prefix(OPAQUE_CURSOR_PREFIX) else {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "invalid opaque cursor prefix"));
    };
    let raw = decode_hex_cursor(hex)?;
    if raw.len() < 25 {
        return Err(ElmdbError::new(ErrorCode::InvalidArgument, "truncated opaque cursor"));
    }
    if &raw[0..16] != expected_plan_hash {
        return Err(ElmdbError::new(
            ErrorCode::InvalidArgument,
            "opaque cursor does not match this query plan, order, or schema epoch",
        ));
    }
    let kind = raw[16];
    let key = EntityKey(u64::from_le_bytes(raw[17..25].try_into().expect("8")));
    match (kind, expected_order) {
        (CURSOR_KIND_ENTITY_KEY, OrderSpec::EntityKey(_)) => {
            if raw.len() != 25 {
                return Err(ElmdbError::new(ErrorCode::InvalidArgument, "corrupt entityKey cursor length"));
            }
            Ok(Cursor::EntityKey(key))
        }
        (CURSOR_KIND_SCORE, OrderSpec::Score(_)) => {
            if raw.len() != 33 {
                return Err(ElmdbError::new(ErrorCode::InvalidArgument, "corrupt score cursor length"));
            }
            let score = f64::from_bits(u64::from_le_bytes(raw[25..33].try_into().expect("8")));
            if !score.is_finite() {
                return Err(ElmdbError::new(ErrorCode::InvalidArgument, "score cursor contains non-finite score"));
            }
            Ok(Cursor::Score { score, key })
        }
        (CURSOR_KIND_FIELD, OrderSpec::Field { .. }) => {
            let (value, consumed) = elmdb_wire::decode_value(&raw[25..])
                .map_err(|_| ElmdbError::new(ErrorCode::InvalidArgument, "corrupt field cursor value"))?;
            if 25 + consumed != raw.len() {
                return Err(ElmdbError::new(ErrorCode::InvalidArgument, "trailing bytes in field cursor"));
            }
            Ok(Cursor::Field { value, key })
        }
        (CURSOR_KIND_OFFSET, _) => {
            if raw.len() != 25 {
                return Err(ElmdbError::new(ErrorCode::InvalidArgument, "corrupt offset cursor length"));
            }
            Ok(Cursor::Offset(key.0))
        }
        _ => Err(ElmdbError::new(ErrorCode::InvalidArgument, "opaque cursor kind does not match OrderSlice")),
    }
}

fn encode_plan_next_cursor(root: &LogicalNode, cursor: Option<&Cursor>) -> Option<String> {
    let cursor = cursor?;
    let order_node = match root {
        LogicalNode::Terminal { input, .. } => input.as_ref(),
        other => other,
    };
    let LogicalNode::OrderSlice { input, order, .. } = order_node else {
        return None;
    };
    let hash = plan_cursor_fingerprint(input, order);
    Some(encode_opaque_cursor(&hash, cursor))
}

/// Converts an internal integer-ID `QueryResult` directly into an external string-ID `QueryAnswer`
/// in a single pass (moving `String`s and resolving `EntityRef`s without allocating an intermediate
/// `CanonicalQueryAnswer`), using a per-response `EntityKey -> ext_id` cache so repeated lookups
/// do 1 LMDB read instead of N.
pub fn materialize_query_answer<F>(
    schema: &CompiledSchema,
    plan: &LogicalPlan,
    result: QueryResult,
    explain: Option<&ExplainPlan>,
    next_cursor: Option<&Cursor>,
    mut resolve_key: F,
) -> Result<QueryAnswer>
where
    F: FnMut(EntityKey) -> Result<Option<String>>,
{
    let mut key_cache: rustc_hash::FxHashMap<EntityKey, String> = rustc_hash::FxHashMap::default();
    let mut lookup = |k: EntityKey| -> Result<String> {
        if let Some(s) = key_cache.get(&k) {
            return Ok(s.clone());
        }
        let ext = resolve_key(k)?.unwrap_or_else(|| format!("__deleted:{}", k.0));
        key_cache.insert(k, ext.clone());
        Ok(ext)
    };

    let body = match result {
        QueryResult::Ids(keys) => {
            let mut ids = Vec::with_capacity(keys.len());
            for k in keys {
                ids.push(lookup(k)?);
            }
            QueryAnswerBody::Ids { ids }
        }
        QueryResult::Rows(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                out.push(materialize_projected_json_row(schema, r, &mut lookup)?);
            }
            QueryAnswerBody::Rows { rows: out }
        }
        QueryResult::Hits(hs) => {
            let mut hits = Vec::with_capacity(hs.len());
            for h in hs {
                let row =
                    h.row.map(|r| materialize_projected_json_row(schema, r, &mut lookup).map(Box::new)).transpose()?;
                hits.push(Hit { id: lookup(h.key)?, score: h.score, row, highlights: h.highlights.map(Box::new) });
            }
            QueryAnswerBody::Hits { hits }
        }
        QueryResult::Count(count) => QueryAnswerBody::Count { count },
        QueryResult::Exists(exists) => QueryAnswerBody::Exists { exists },
        QueryResult::Sum(sum) => QueryAnswerBody::Sum { sum },
        QueryResult::MinMax { min, max } => QueryAnswerBody::MinMax {
            min: min.map(|v| canonical_into_json_resolved(v, &mut lookup)).transpose()?,
            max: max.map(|v| canonical_into_json_resolved(v, &mut lookup)).transpose()?,
        },
        QueryResult::GroupCounts(gc) => {
            let mut groups = Vec::with_capacity(gc.len());
            for (v, c) in gc {
                groups.push((canonical_into_json_resolved(v, &mut lookup)?, c));
            }
            QueryAnswerBody::GroupCounts { groups }
        }
        QueryResult::Groups(gs) => {
            let mut groups = Vec::with_capacity(gs.len());
            for (v, ks) in gs {
                let mut ids = Vec::with_capacity(ks.len());
                for k in ks {
                    ids.push(lookup(k)?);
                }
                groups.push((canonical_into_json_resolved(v, &mut lookup)?, ids));
            }
            QueryAnswerBody::Groups { groups }
        }
        QueryResult::Degrees(ds) => {
            let mut degrees = Vec::with_capacity(ds.len());
            for (k, d) in ds {
                degrees.push((lookup(k)?, d));
            }
            QueryAnswerBody::Degrees { degrees }
        }
        QueryResult::GraphGroups(gs) => {
            let mut groups = Vec::with_capacity(gs.len());
            for g in gs {
                let mut ids = Vec::with_capacity(g.len());
                for k in g {
                    ids.push(lookup(k)?);
                }
                groups.push(ids);
            }
            QueryAnswerBody::GraphGroups { groups }
        }
        QueryResult::GraphTopo(t) => {
            let mut order = Vec::with_capacity(t.order.len());
            for k in t.order {
                order.push(lookup(k)?);
            }
            QueryAnswerBody::GraphTopo { order, cycles: t.cycles }
        }
        QueryResult::GraphPpr(p) => {
            let mut scores = Vec::with_capacity(p.scores.len());
            for (k, score) in p.scores {
                scores.push(Hit { id: lookup(k)?, score, row: None, highlights: None });
            }
            QueryAnswerBody::GraphPpr { scores, converged: p.converged, iterations: p.iterations }
        }
    };

    let explain_json = explain
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| ElmdbError::new(ErrorCode::Internal, e.to_string()))?;

    let next_cursor = encode_plan_next_cursor(&plan.root, next_cursor);
    Ok(QueryAnswer { body, explain: explain_json, next_cursor })
}

/// Lossless canonical materializer: resolves `EntityRef`s while keeping `Timestamp`, `Bytes`,
/// and exact 64-bit integers as native `CanonicalValue`s without JSON expansion.
pub fn materialize_query_answer_canonical<F>(
    schema: &CompiledSchema,
    plan: &LogicalPlan,
    result: QueryResult,
    explain: Option<&ExplainPlan>,
    next_cursor: Option<&Cursor>,
    mut resolve_key: F,
) -> Result<CanonicalQueryAnswer>
where
    F: FnMut(EntityKey) -> Result<Option<String>>,
{
    let mut key_cache: rustc_hash::FxHashMap<EntityKey, String> = rustc_hash::FxHashMap::default();
    let mut lookup = |k: EntityKey| -> Result<String> {
        if let Some(s) = key_cache.get(&k) {
            return Ok(s.clone());
        }
        let ext = resolve_key(k)?.unwrap_or_else(|| format!("__deleted:{}", k.0));
        key_cache.insert(k, ext.clone());
        Ok(ext)
    };

    let body = match result {
        QueryResult::Ids(keys) => {
            let mut ids = Vec::with_capacity(keys.len());
            for k in keys {
                ids.push(lookup(k)?);
            }
            CanonicalQueryAnswerBody::Ids { ids }
        }
        QueryResult::Rows(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                out.push(materialize_projected_canonical_row(schema, r, &mut lookup)?);
            }
            CanonicalQueryAnswerBody::Rows { rows: out }
        }
        QueryResult::Hits(hs) => {
            let mut hits = Vec::with_capacity(hs.len());
            for h in hs {
                let row = h
                    .row
                    .map(|r| materialize_projected_canonical_row(schema, r, &mut lookup).map(Box::new))
                    .transpose()?;
                hits.push(CanonicalHit {
                    id: lookup(h.key)?,
                    score: h.score,
                    row,
                    highlights: h.highlights.map(Box::new),
                });
            }
            CanonicalQueryAnswerBody::Hits { hits }
        }
        QueryResult::Count(count) => CanonicalQueryAnswerBody::Count { count },
        QueryResult::Exists(exists) => CanonicalQueryAnswerBody::Exists { exists },
        QueryResult::Sum(sum) => CanonicalQueryAnswerBody::Sum { sum },
        QueryResult::MinMax { mut min, mut max } => {
            if let Some(v) = &mut min {
                resolve_canonical_refs_in_place(v, &mut lookup)?;
            }
            if let Some(v) = &mut max {
                resolve_canonical_refs_in_place(v, &mut lookup)?;
            }
            CanonicalQueryAnswerBody::MinMax { min, max }
        }
        QueryResult::GroupCounts(gc) => {
            let mut groups = Vec::with_capacity(gc.len());
            for (mut v, c) in gc {
                resolve_canonical_refs_in_place(&mut v, &mut lookup)?;
                groups.push((v, c));
            }
            CanonicalQueryAnswerBody::GroupCounts { groups }
        }
        QueryResult::Groups(gs) => {
            let mut groups = Vec::with_capacity(gs.len());
            for (mut v, ks) in gs {
                let mut ids = Vec::with_capacity(ks.len());
                for k in ks {
                    ids.push(lookup(k)?);
                }
                resolve_canonical_refs_in_place(&mut v, &mut lookup)?;
                groups.push((v, ids));
            }
            CanonicalQueryAnswerBody::Groups { groups }
        }
        QueryResult::Degrees(ds) => {
            let mut degrees = Vec::with_capacity(ds.len());
            for (k, d) in ds {
                degrees.push((lookup(k)?, d));
            }
            CanonicalQueryAnswerBody::Degrees { degrees }
        }
        QueryResult::GraphGroups(gs) => {
            let mut groups = Vec::with_capacity(gs.len());
            for g in gs {
                let mut ids = Vec::with_capacity(g.len());
                for k in g {
                    ids.push(lookup(k)?);
                }
                groups.push(ids);
            }
            CanonicalQueryAnswerBody::GraphGroups { groups }
        }
        QueryResult::GraphTopo(t) => {
            let mut order = Vec::with_capacity(t.order.len());
            for k in t.order {
                order.push(lookup(k)?);
            }
            CanonicalQueryAnswerBody::GraphTopo { order, cycles: t.cycles }
        }
        QueryResult::GraphPpr(p) => {
            let mut scores = Vec::with_capacity(p.scores.len());
            for (k, score) in p.scores {
                scores.push(CanonicalHit { id: lookup(k)?, score, row: None, highlights: None });
            }
            CanonicalQueryAnswerBody::GraphPpr { scores, converged: p.converged, iterations: p.iterations }
        }
    };

    let explain_json = explain
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| ElmdbError::new(ErrorCode::Internal, e.to_string()))?;

    let next_cursor = encode_plan_next_cursor(&plan.root, next_cursor);
    Ok(CanonicalQueryAnswer { body, explain: explain_json, next_cursor })
}

fn materialize_projected_canonical_row<F>(
    schema: &CompiledSchema,
    r: elmdb_query::ProjectedRow,
    lookup: &mut F,
) -> Result<CanonicalRow>
where
    F: FnMut(EntityKey) -> Result<String>,
{
    let tdef = schema.type_by_id(r.type_id);
    let type_name = tdef.map(|t| t.name.clone()).unwrap_or_default();
    let mut fields = BTreeMap::new();
    if let Some(td) = tdef {
        elmdb_engine::visit_resolved_row_fields_owned(td, r.fields, r.extra, |fname, mut val| {
            resolve_canonical_refs_in_place(&mut val, lookup)?;
            fields.insert(fname, val);
            Ok::<(), ElmdbError>(())
        })?;
    } else {
        for (fid, mut val) in r.fields {
            resolve_canonical_refs_in_place(&mut val, lookup)?;
            fields.insert(format!("f{}", fid.0), val);
        }
        for (k, mut val) in r.extra {
            resolve_canonical_refs_in_place(&mut val, lookup)?;
            fields.insert(k, val);
        }
    }
    Ok(CanonicalRow { id: r.id, type_name, trashed: r.trashed, fields })
}

fn materialize_projected_json_row<F>(
    schema: &CompiledSchema,
    r: elmdb_query::ProjectedRow,
    lookup: &mut F,
) -> Result<Row>
where
    F: FnMut(EntityKey) -> Result<String>,
{
    let tdef = schema.type_by_id(r.type_id);
    let type_name = tdef.map(|t| t.name.clone()).unwrap_or_default();
    let mut fields = BTreeMap::new();
    if let Some(td) = tdef {
        elmdb_engine::visit_resolved_row_fields_owned(td, r.fields, r.extra, |fname, val| {
            fields.insert(fname, canonical_into_json_resolved(val, lookup)?);
            Ok::<(), ElmdbError>(())
        })?;
    } else {
        for (fid, val) in r.fields {
            fields.insert(format!("f{}", fid.0), canonical_into_json_resolved(val, lookup)?);
        }
        for (k, val) in r.extra {
            fields.insert(k, canonical_into_json_resolved(val, lookup)?);
        }
    }
    Ok(Row { id: r.id, type_name, trashed: r.trashed, fields })
}

fn resolve_canonical_refs_in_place<F>(v: &mut CanonicalValue, lookup: &mut F) -> Result<()>
where
    F: FnMut(EntityKey) -> Result<String>,
{
    match v {
        CanonicalValue::EntityRef(k) => {
            *v = CanonicalValue::String(lookup(EntityKey(*k))?);
        }
        CanonicalValue::DanglingRef(s) => {
            *v = CanonicalValue::String(std::mem::take(s));
        }
        CanonicalValue::Array(xs) => {
            for x in xs {
                resolve_canonical_refs_in_place(x, lookup)?;
            }
        }
        CanonicalValue::Object(entries) => {
            for (_, val) in entries {
                resolve_canonical_refs_in_place(val, lookup)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn canonical_into_json_resolved<F>(v: CanonicalValue, lookup: &mut F) -> Result<serde_json::Value>
where
    F: FnMut(EntityKey) -> Result<String>,
{
    Ok(match v {
        CanonicalValue::Null => serde_json::Value::Null,
        CanonicalValue::Bool(b) => serde_json::Value::Bool(b),
        CanonicalValue::Int(i) => serde_json::Value::Number(i.into()),
        CanonicalValue::Float(f) => {
            serde_json::Number::from_f64(f).map_or(serde_json::Value::Null, serde_json::Value::Number)
        }
        CanonicalValue::Timestamp { ms, .. } => serde_json::Value::Number(ms.into()),
        CanonicalValue::String(s) | CanonicalValue::DanglingRef(s) => serde_json::Value::String(s),
        CanonicalValue::EntityRef(k) => serde_json::Value::String(lookup(EntityKey(k))?),
        CanonicalValue::Bytes(b) => serde_json::Value::Array(b.into_iter().map(serde_json::Value::from).collect()),
        CanonicalValue::Array(xs) => {
            let mut out = Vec::with_capacity(xs.len());
            for x in xs {
                out.push(canonical_into_json_resolved(x, lookup)?);
            }
            serde_json::Value::Array(out)
        }
        CanonicalValue::Object(entries) => {
            let mut out = serde_json::Map::with_capacity(entries.len());
            for (k, val) in entries {
                out.insert(k, canonical_into_json_resolved(val, lookup)?);
            }
            serde_json::Value::Object(out)
        }
    })
}

fn resolve_canonical_refs<F>(v: &CanonicalValue, lookup: &mut F) -> Result<CanonicalValue>
where
    F: FnMut(EntityKey) -> Result<String>,
{
    let mut owned = v.clone();
    resolve_canonical_refs_in_place(&mut owned, lookup)?;
    Ok(owned)
}

/// Builds a representative compiled schema covering every `FieldKind`, relation, and index kind
/// for protocol/coercion fuzzing and testing.
#[doc(hidden)]
pub fn fuzz_representative_schema() -> CompiledSchema {
    let proto: Schema = serde_json::from_value(serde_json::json!({
        "types": {
            "Target": {
                "fields": { "label": { "type": "string" } },
                "indexes": {}
            },
            "Item": {
                "fields": {
                    "s": { "type": "string" },
                    "i": { "type": "integer" },
                    "i64": { "type": "int64" },
                    "f": { "type": "number" },
                    "b": { "type": "boolean" },
                    "ts": { "type": "timestamp" },
                    "bin": { "type": "bytes" },
                    "en": { "type": "enum", "values": ["a", "b", "c"] },
                    "rf": { "type": "ref", "to": ["Target"] },
                    "lst": { "type": "list", "of": { "type": "integer" } },
                    "obj": { "type": "object", "fields": { "k": { "type": "string" } } },
                    "any": { "type": "any" }
                },
                "indexes": {
                    "by_s": { "kind": "value", "fields": ["s"] },
                    "ord_s": { "kind": "order", "field": "s", "locale": "en" },
                    "trig_s": { "kind": "trigram", "fields": ["s"] },
                    "txt_s": { "kind": "text", "fields": [["s", 1]] },
                    "vec_s": { "kind": "vector", "fields": ["s"], "dims": 4, "quantization": "sq8" },
                    "rk": { "kind": "rank", "relations": ["links"], "weighted": true }
                }
            }
        },
        "relations": {
            "links": {
                "cardinality": "manyToMany",
                "weighted": true,
                "endpoints": [
                    { "source": "Item", "target": "Item" },
                    { "source": "Item", "target": "Target" }
                ]
            }
        }
    }))
    .expect("representative fuzz schema JSON must be valid");
    let raw: RawSchema = (&proto).into();
    CompiledSchema::compile(&raw, None).expect("representative fuzz schema must compile").0
}

/// Exercises JSON-to-canonical conversion, direct field coercion across every `FieldKind` of `schema`,
/// schema compilation (`RawSchema` and protocol `Schema`), and `compile_query_spec` against `schema`.
///
/// Returns `(coercion_attempts, compiled_query_ok)` for reachability verification in tests.
#[doc(hidden)]
pub fn fuzz_protocol_coerce_input(schema: &CompiledSchema, data: &[u8]) -> (usize, bool) {
    let mut coercions = 0usize;
    if let Ok(json_val) = serde_json::from_slice::<serde_json::Value>(data) {
        let _ = json_to_canonical(&json_val);
        let mut resolve_stub = |_ext: &str| Ok(Some(EntityKey(1)));
        for tdef in &schema.types {
            for fdef in tdef.fields() {
                let _ = coerce_json_for_field(&json_val, &fdef.kind, &mut resolve_stub);
                coercions += 1;
            }
        }
    }
    if let Ok(raw) = serde_json::from_slice::<RawSchema>(data) {
        let _ = CompiledSchema::compile(&raw, None);
    }
    if let Ok(proto_schema) = serde_json::from_slice::<Schema>(data) {
        let raw: RawSchema = (&proto_schema).into();
        let _ = CompiledSchema::compile(&raw, None);
    }
    let query_ok = serde_json::from_slice::<QuerySpec>(data)
        .ok()
        .is_some_and(|spec| compile_query_spec(schema, &spec, |_ext| Ok(Some(EntityKey(1)))).is_ok());
    (coercions, query_ok)
}

/// Exercises opaque pagination cursor decoding across all `OrderSpec` variants without panicking.
#[doc(hidden)]
pub fn fuzz_decode_opaque_cursor(data: &[u8]) -> bool {
    let Ok(token) = std::str::from_utf8(data) else {
        return false;
    };
    let hash = [0xA5u8; 16];
    let orders = [
        OrderSpec::EntityKey(OrderDir::Asc),
        OrderSpec::Score(OrderDir::Desc),
        OrderSpec::Field { field: elmdb_engine::FieldId(0), dir: OrderDir::Asc, locale: None },
    ];
    let mut any_ok = false;
    for order in &orders {
        if decode_opaque_cursor(token, &hash, order).is_ok() {
            any_ok = true;
        }
    }
    any_ok
}

#[cfg(test)]
mod stack3_protocol_tests {
    use super::*;
    use elmdb_engine::{FieldId, IndexId, TypeId};
    use elmdb_projections::{BuildState, IndexStatus as ProjIndexStatus};
    use elmdb_query::{LogicalNode, OrderDir, OrderSpec, SourceSpec, TerminalSpec};

    #[test]
    fn stack3_protocol_cursor_codec_index_status_and_bounds() {
        // 1. `IndexStatus::from_proj` covers all 5 `BuildState` variants!
        let mut fields = BTreeMap::new();
        fields.insert(
            "t".into(),
            elmdb_engine::RawField { kind: elmdb_engine::RawFieldKind::String, optional: false, nullable: false },
        );
        let mut indexes = BTreeMap::new();
        indexes.insert(
            "i".into(),
            elmdb_engine::RawIndex {
                kind: elmdb_engine::RawIndexKind::Value {
                    fields: vec!["t".into()],
                    unique: false,
                    store_ext_id: true,
                    include: vec![],
                    preview_field: None,
                },
            },
        );
        let mut types = BTreeMap::new();
        types.insert("D".into(), elmdb_engine::RawType { fields, indexes, ..Default::default() });
        let mut relations = BTreeMap::new();
        relations.insert(
            "r".into(),
            elmdb_engine::RawRelation {
                cardinality: elmdb_engine::Cardinality::ManyToMany,
                acyclic: false,
                weighted: false,
                endpoints: vec![elmdb_engine::RawEndpoint { source: "D".into(), target: "D".into() }],
                declared_by: None,
            },
        );
        let (schema, _) =
            elmdb_engine::CompiledSchema::compile(&elmdb_engine::RawSchema { types, relations }, None).unwrap();
        let idx_id = schema.indexes[0].id;
        let mk = |state: BuildState| {
            IndexStatus::from_proj(&schema, &ProjIndexStatus { index_id: idx_id, name: "i".into(), state })
        };
        assert_eq!(mk(BuildState::Ready).state, "ready");
        assert_eq!(mk(BuildState::Building { built_up_to: EntityKey(1), high_water: EntityKey(9) }).state, "building");
        let reb = mk(BuildState::Rebuilding { built_up_to: EntityKey(2), high_water: EntityKey(10) });
        assert_eq!(reb.state, "rebuilding");
        assert_eq!(reb.built_up_to, Some(2));
        assert_eq!(reb.high_water, Some(10));
        let deg = mk(BuildState::Degraded { code: ErrorCode::Io, message: "disk".into() });
        assert_eq!(deg.state, "degraded");
        assert_eq!(deg.error.as_deref(), Some("disk"));
        assert_eq!(mk(BuildState::Failed { code: ErrorCode::UniqueViolation, message: "dup".into() }).state, "failed");

        // 2. Opaque cursor encode/decode/verify across EntityKey, Score, Field + all malformed cases!
        let src = LogicalNode::Source(SourceSpec::Type { type_id: TypeId(1), include_trashed: false });
        let ord_ek = OrderSpec::EntityKey(OrderDir::Asc);
        let ord_sc = OrderSpec::Score(OrderDir::Desc);
        let ord_f = OrderSpec::Field { field: FieldId(1), dir: OrderDir::Asc, locale: None };

        let h_ek = plan_cursor_fingerprint(&src, &ord_ek);
        let h_sc = plan_cursor_fingerprint(&src, &ord_sc);
        let h_f = plan_cursor_fingerprint(&src, &ord_f);
        assert_ne!(h_ek, h_sc);

        let t_ek = encode_opaque_cursor(&h_ek, &Cursor::EntityKey(EntityKey(42)));
        assert_eq!(decode_opaque_cursor(&t_ek, &h_ek, &ord_ek).unwrap(), Cursor::EntityKey(EntityKey(42)));
        let t_sc = encode_opaque_cursor(&h_sc, &Cursor::Score { score: 1.25, key: EntityKey(7) });
        assert_eq!(
            decode_opaque_cursor(&t_sc, &h_sc, &ord_sc).unwrap(),
            Cursor::Score { score: 1.25, key: EntityKey(7) }
        );
        let t_f = encode_opaque_cursor(
            &h_f,
            &Cursor::Field { value: CanonicalValue::String("hi".into()), key: EntityKey(3) },
        );
        assert_eq!(
            decode_opaque_cursor(&t_f, &h_f, &ord_f).unwrap(),
            Cursor::Field { value: CanonicalValue::String("hi".into()), key: EntityKey(3) }
        );
        let t_off = encode_opaque_cursor(&h_f, &Cursor::Offset(123));
        assert_eq!(decode_opaque_cursor(&t_off, &h_f, &ord_f).unwrap(), Cursor::Offset(123));

        // Malformed prefix, odd hex, bad hi/lo hex, truncated (<25B), wrong plan hash, wrong len, NaN score, corrupt field, trailing bytes, kind mismatch!
        assert!(decode_opaque_cursor("bad:00", &h_ek, &ord_ek).is_err());
        assert!(decode_hex_cursor("abc").is_err());
        assert!(decode_hex_cursor("g0").is_err());
        assert!(decode_hex_cursor("0g").is_err());
        assert!(decode_opaque_cursor("ec1:001122", &h_ek, &ord_ek).is_err());
        assert!(decode_opaque_cursor(&t_ek, &h_sc, &ord_ek).is_err());
        assert!(decode_opaque_cursor(&format!("{t_ek}00"), &h_ek, &ord_ek).is_err());
        assert!(decode_opaque_cursor(&format!("{t_sc}00"), &h_sc, &ord_sc).is_err());
        let t_nan = encode_opaque_cursor(&h_sc, &Cursor::Score { score: f64::NAN, key: EntityKey(1) });
        assert!(decode_opaque_cursor(&t_nan, &h_sc, &ord_sc).is_err());
        assert!(decode_opaque_cursor(&format!("{t_f}ff"), &h_f, &ord_f).is_err());
        // Corrupt field value tag (0xFE)
        let mut bad_field_hex = t_f[..OPAQUE_CURSOR_PREFIX.len() + 25 * 2].to_string();
        bad_field_hex.push_str("fe");
        assert!(decode_opaque_cursor(&bad_field_hex, &h_f, &ord_f).is_err());
        // Kind mismatch (entityKey token decoded with Score order, matching hash)
        assert!(decode_opaque_cursor(&t_ek, &h_ek, &ord_sc).is_err());

        // `encode_plan_next_cursor`: Terminal(OrderSlice), bare OrderSlice, non-OrderSlice, None!
        let bare_os = LogicalNode::OrderSlice {
            input: Box::new(src.clone()),
            order: ord_ek.clone(),
            after: None,
            limit: Some(5),
        };
        let term_os = LogicalNode::Terminal { input: Box::new(bare_os.clone()), terminal: TerminalSpec::Ids };
        let c = Cursor::EntityKey(EntityKey(5));
        assert!(encode_plan_next_cursor(&term_os, Some(&c)).is_some());
        assert!(encode_plan_next_cursor(&bare_os, Some(&c)).is_some());
        assert!(encode_plan_next_cursor(&src, Some(&c)).is_none());
        assert!(encode_plan_next_cursor(&term_os, None).is_none());

        // 3. `compile_query_spec`: afterCursor combined with afterId / afterScore / afterValue rejected,
        //    and exact boundary `iterations == 10_000` accepted!
        let noop_res = |_: &str| Ok(Some(EntityKey(1)));
        for (aid, asc, aval) in
            [(Some("x".into()), None, None), (None, Some(1.0), None), (None, None, Some(serde_json::json!("v")))]
        {
            let err = compile_query_spec(
                &schema,
                &QuerySpec {
                    source: QuerySource::Type { type_name: "D".into(), include_trashed: false },
                    steps: vec![QueryStep::OrderSlice {
                        by: "id".into(),
                        field: None,
                        dir: "asc".into(),
                        locale: None,
                        after_id: aid,
                        after_score: asc,
                        after_value: aval,
                        after_cursor: Some(t_ek.clone()),
                        offset: None,
                        limit: Some(5),
                    }],
                    terminal: Some(QueryTerminal::Ids),
                    explain: false,
                },
                noop_res,
            )
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgument);
        }
        assert!(
            compile_query_spec(
                &schema,
                &QuerySpec {
                    source: QuerySource::Type { type_name: "D".into(), include_trashed: false },
                    steps: vec![QueryStep::GraphPpr {
                        rel_kinds: vec!["r".into()],
                        weighted: false,
                        seeds: vec![("x".into(), 1.0)],
                        damping: 0.85,
                        iterations: 10_000,
                        tolerance: 1e-6,
                    }],
                    terminal: Some(QueryTerminal::Ids),
                    explain: false,
                },
                noop_res,
            )
            .is_ok()
        );
        assert!(
            compile_query_spec(
                &schema,
                &QuerySpec {
                    source: QuerySource::Type { type_name: "D".into(), include_trashed: false },
                    steps: vec![QueryStep::GraphLeiden {
                        rel_kinds: vec!["r".into()],
                        weighted: false,
                        resolution: 1.0,
                        seed: 1,
                        iterations: 10_000,
                    }],
                    terminal: Some(QueryTerminal::Ids),
                    explain: false,
                },
                noop_res,
            )
            .is_ok()
        );
        // FuzzyLabel `max_distance` boundary: 0, 1, 2 accepted; 3 rejected (kills `> 2` mutants at compile_score).
        for (dist, expect_ok) in [(0u8, true), (1, true), (2, true), (3, false)] {
            let res = compile_query_spec(
                &schema,
                &QuerySpec {
                    source: QuerySource::Type { type_name: "D".into(), include_trashed: false },
                    steps: vec![QueryStep::Score {
                        spec: QueryScore::FuzzyLabel { field: "t".into(), query: "abc".into(), max_distance: dist },
                    }],
                    terminal: Some(QueryTerminal::Ids),
                    explain: false,
                },
                noop_res,
            );
            assert_eq!(res.is_ok(), expect_ok, "fuzzy max_distance={dist} expect_ok={expect_ok}");
        }
        let _ = IndexId(0);
    }

    #[test]
    fn stack4_canonical_coercion_literal_cursor_and_watch_hash_all_variants() {
        use elmdb_engine::FieldKind;
        // Keep compile test free of SubDbPool.

        // 1. `coerce_canonical_for_field_depth` covers every FieldKind, bounds, depth limit, and ref lookup:
        let mut res_id =
            |ext: &str| -> Result<Option<EntityKey>> { Ok(if ext == "known" { Some(EntityKey(77)) } else { None }) };
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::Null, &FieldKind::Integer, &mut res_id).unwrap(),
            CanonicalValue::Null
        );
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::Float(42.0), &FieldKind::Integer, &mut res_id).unwrap(),
            CanonicalValue::Int(42)
        );
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::Float(42.5), &FieldKind::Int64, &mut res_id).unwrap(),
            CanonicalValue::Float(42.5)
        );
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::Int(1234), &FieldKind::Timestamp, &mut res_id).unwrap(),
            CanonicalValue::Timestamp { ms: 1234, ns: 0 }
        );
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::Float(1234.0), &FieldKind::Timestamp, &mut res_id).unwrap(),
            CanonicalValue::Timestamp { ms: 1234, ns: 0 }
        );
        assert_eq!(
            coerce_canonical_for_field(
                &CanonicalValue::Timestamp { ms: 50, ns: 9 },
                &FieldKind::Timestamp,
                &mut res_id
            )
            .unwrap(),
            CanonicalValue::Timestamp { ms: 50, ns: 9 }
        );
        let ts_obj =
            CanonicalValue::object(vec![("ms".into(), CanonicalValue::Int(99)), ("ns".into(), CanonicalValue::Int(5))])
                .unwrap();
        assert_eq!(
            coerce_canonical_for_field(&ts_obj, &FieldKind::Timestamp, &mut res_id).unwrap(),
            CanonicalValue::Timestamp { ms: 99, ns: 5 }
        );
        let ts_bad_ns = CanonicalValue::object(vec![
            ("ms".into(), CanonicalValue::Int(99)),
            ("ns".into(), CanonicalValue::Int(1_000_000_000)),
        ])
        .unwrap();
        assert_eq!(
            coerce_canonical_for_field(&ts_bad_ns, &FieldKind::Timestamp, &mut res_id).unwrap_err().code,
            ErrorCode::ValidationFailed
        );
        let ts_str_ns = CanonicalValue::object(vec![
            ("ms".into(), CanonicalValue::Int(99)),
            ("ns".into(), CanonicalValue::String("x".into())),
        ])
        .unwrap();
        assert_eq!(
            coerce_canonical_for_field(&ts_str_ns, &FieldKind::Timestamp, &mut res_id).unwrap_err().code,
            ErrorCode::ValidationFailed
        );
        let ref_kind = FieldKind::Ref { to: vec![TypeId(1)], on_delete: elmdb_engine::OnDeletePolicy::Restrict };
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::String("known".into()), &ref_kind, &mut res_id).unwrap(),
            CanonicalValue::EntityRef(77)
        );
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::String("missing".into()), &ref_kind, &mut res_id).unwrap(),
            CanonicalValue::DanglingRef("missing".into())
        );
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::Bytes(vec![1, 2]), &FieldKind::Bytes, &mut res_id).unwrap(),
            CanonicalValue::Bytes(vec![1, 2])
        );
        assert_eq!(
            coerce_canonical_for_field(
                &CanonicalValue::Array(vec![CanonicalValue::Int(1), CanonicalValue::Int(255)]),
                &FieldKind::Bytes,
                &mut res_id
            )
            .unwrap(),
            CanonicalValue::Bytes(vec![1, 255])
        );
        assert_eq!(
            coerce_canonical_for_field(
                &CanonicalValue::Array(vec![CanonicalValue::Int(256)]),
                &FieldKind::Bytes,
                &mut res_id
            )
            .unwrap_err()
            .code,
            ErrorCode::ValidationFailed
        );
        assert_eq!(
            coerce_canonical_for_field(
                &CanonicalValue::Array(vec![CanonicalValue::Int(10)]),
                &FieldKind::List(Box::new(FieldKind::Timestamp)),
                &mut res_id
            )
            .unwrap(),
            CanonicalValue::Array(vec![CanonicalValue::Timestamp { ms: 10, ns: 0 }])
        );
        // Depth > MAX_VALUE_DEPTH rejected:
        assert_eq!(
            coerce_canonical_for_field_depth(
                &CanonicalValue::Int(1),
                &FieldKind::Integer,
                &mut res_id,
                elmdb_wire::MAX_VALUE_DEPTH + 1
            )
            .unwrap_err()
            .code,
            ErrorCode::ValidationFailed
        );

        // 2. `LiteralCursor` + `OrderSlice` consumed, skipped, and mismatch error cases:
        let mut fields = BTreeMap::new();
        fields.insert(
            "ts".into(),
            elmdb_engine::RawField { kind: elmdb_engine::RawFieldKind::Timestamp, optional: false, nullable: false },
        );
        let mut types = BTreeMap::new();
        types.insert("D".into(), elmdb_engine::RawType { fields, indexes: BTreeMap::new(), ..Default::default() });
        let (schema, _) =
            elmdb_engine::CompiledSchema::compile(&elmdb_engine::RawSchema { types, relations: BTreeMap::new() }, None)
                .unwrap();
        let order_consumed = CanonicalQuerySpec {
            spec: QuerySpec {
                source: QuerySource::Type { type_name: "D".into(), include_trashed: false },
                steps: vec![QueryStep::OrderSlice {
                    by: "field".into(),
                    field: Some("ts".into()),
                    dir: "asc".into(),
                    locale: None,
                    after_cursor: None,
                    after_id: Some("known".into()),
                    after_score: None,
                    after_value: Some(serde_json::Value::Bool(true)),
                    offset: None,
                    limit: Some(5),
                }],
                terminal: Some(QueryTerminal::Ids),
                explain: false,
            },
            literals: vec![CanonicalValue::Timestamp { ms: 500, ns: 0 }],
        };
        assert!(compile_query_spec_canonical(&schema, &order_consumed, &mut res_id).is_ok());

        // Skipped `after_value` (no `after_id`) still consumes the literal cleanly via `skip_one`!
        let mut order_skipped = order_consumed.clone();
        if let QueryStep::OrderSlice { ref mut after_id, .. } = order_skipped.spec.steps[0] {
            *after_id = None;
        }
        assert!(compile_query_spec_canonical(&schema, &order_skipped, &mut res_id).is_ok());

        // Extra unconsumed literal fails `LiteralCursor::finish` cleanly!
        let mut extra_lit = order_consumed.clone();
        extra_lit.literals.push(CanonicalValue::Int(1));
        assert_eq!(
            compile_query_spec_canonical(&schema, &extra_lit, &mut res_id).unwrap_err().code,
            ErrorCode::Internal
        );

        // Missing literal in `skip_one` fails cleanly!
        let mut bad_skip = order_skipped;
        bad_skip.literals = vec![CanonicalValue::Int(1)];
        bad_skip.spec.steps.push(bad_skip.spec.steps[0].clone());
        assert_eq!(
            compile_query_spec_canonical(&schema, &bad_skip, &mut res_id).unwrap_err().code,
            ErrorCode::Internal
        );

        // 3. `watch_hash_128` covers EVERY `CanonicalQueryAnswerBody` variant + `-0.0`/`+0.0` +
        //    `Timestamp` vs `Int` + `Bytes` vs `Array` + `highlights` + `next_cursor`!
        let mk_ans = |body: CanonicalQueryAnswerBody, cur: Option<&str>| CanonicalQueryAnswer {
            body,
            explain: None,
            next_cursor: cur.map(str::to_owned),
        };
        let row_ts = CanonicalRow {
            id: "r1".into(),
            type_name: "D".into(),
            trashed: false,
            fields: BTreeMap::from([("v".into(), CanonicalValue::Timestamp { ms: 1000, ns: 0 })]),
        };
        let row_int = CanonicalRow {
            id: "r1".into(),
            type_name: "D".into(),
            trashed: false,
            fields: BTreeMap::from([("v".into(), CanonicalValue::Int(1000))]),
        };
        let row_bytes = CanonicalRow {
            id: "r1".into(),
            type_name: "D".into(),
            trashed: false,
            fields: BTreeMap::from([("v".into(), CanonicalValue::Bytes(vec![1, 2]))]),
        };
        let row_arr = CanonicalRow {
            id: "r1".into(),
            type_name: "D".into(),
            trashed: false,
            fields: BTreeMap::from([(
                "v".into(),
                CanonicalValue::Array(vec![CanonicalValue::Int(1), CanonicalValue::Int(2)]),
            )]),
        };
        assert_ne!(
            mk_ans(CanonicalQueryAnswerBody::Rows { rows: vec![row_ts.clone()] }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Rows { rows: vec![row_int] }, None).watch_hash_128(),
        );
        assert_ne!(
            mk_ans(CanonicalQueryAnswerBody::Rows { rows: vec![row_bytes] }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Rows { rows: vec![row_arr] }, None).watch_hash_128(),
        );
        // `-0.0` and `+0.0` normalize identically in `Sum` and `Hit.score`, while `1.0` differs!
        assert_eq!(
            mk_ans(CanonicalQueryAnswerBody::Sum { sum: -0.0 }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Sum { sum: 0.0 }, None).watch_hash_128(),
        );
        assert_ne!(
            mk_ans(CanonicalQueryAnswerBody::Sum { sum: 0.0 }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Sum { sum: 1.0 }, None).watch_hash_128(),
        );
        let hit_pos0 = CanonicalHit { id: "a".into(), score: 0.0, row: None, highlights: None };
        let hit_neg0 = CanonicalHit { id: "a".into(), score: -0.0, row: None, highlights: None };
        let hit_hl = CanonicalHit {
            id: "a".into(),
            score: 1.5,
            row: Some(Box::new(row_ts)),
            highlights: Some(Box::new(BTreeMap::from([("f".into(), vec![(0, 1, 3)])]))),
        };
        assert_eq!(
            mk_ans(CanonicalQueryAnswerBody::Hits { hits: vec![hit_pos0.clone()] }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Hits { hits: vec![hit_neg0] }, None).watch_hash_128(),
        );
        assert_ne!(
            mk_ans(CanonicalQueryAnswerBody::Hits { hits: vec![hit_pos0] }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Hits { hits: vec![hit_hl.clone()] }, None).watch_hash_128(),
        );
        // Distinct hashes across every remaining `CanonicalQueryAnswerBody` variant + `next_cursor`:
        let variants = vec![
            mk_ans(CanonicalQueryAnswerBody::Ids { ids: vec!["a".into()] }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Ids { ids: vec!["a".into()] }, Some("ec1:aa")).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Count { count: 1 }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Exists { exists: true }, None).watch_hash_128(),
            mk_ans(
                CanonicalQueryAnswerBody::MinMax {
                    min: Some(CanonicalValue::Int(1)),
                    max: Some(CanonicalValue::Int(2)),
                },
                None,
            )
            .watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::MinMax { min: None, max: None }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::GroupCounts { groups: vec![(CanonicalValue::Int(1), 2)] }, None)
                .watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Groups { groups: vec![(CanonicalValue::Int(1), vec!["a".into()])] }, None)
                .watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::Degrees { degrees: vec![("a".into(), 3)] }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::GraphGroups { groups: vec![vec!["a".into()]] }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::GraphTopo { order: vec!["a".into()], cycles: 1 }, None).watch_hash_128(),
            mk_ans(CanonicalQueryAnswerBody::GraphPpr { scores: vec![hit_hl], converged: true, iterations: 4 }, None)
                .watch_hash_128(),
        ];
        let unique_hashes: std::collections::HashSet<[u8; 16]> = variants.iter().copied().collect();
        assert_eq!(unique_hashes.len(), variants.len(), "every answer variant + cursor must produce a distinct hash");

        // 4. `hash_str` sensitivity (kills `hash_str -> ()`), `exact_f64_to_i64` bounds on both Integer & Timestamp,
        //    and exact `MAX_VALUE_DEPTH` nesting boundary (kills `depth > 64 -> >=` and `depth + 1 -> *`)!
        let row_id_a = CanonicalRow {
            id: "a".into(),
            type_name: "T".into(),
            trashed: false,
            fields: BTreeMap::from([("k".into(), CanonicalValue::Int(1))]),
        };
        let row_id_b = CanonicalRow { id: "b".into(), ..row_id_a.clone() };
        let row_type_b = CanonicalRow { type_name: "U".into(), ..row_id_a.clone() };
        let row_field_b =
            CanonicalRow { fields: BTreeMap::from([("k2".into(), CanonicalValue::Int(1))]), ..row_id_a.clone() };
        let h_a = mk_ans(CanonicalQueryAnswerBody::Rows { rows: vec![row_id_a] }, None).watch_hash_128();
        assert_ne!(h_a, mk_ans(CanonicalQueryAnswerBody::Rows { rows: vec![row_id_b] }, None).watch_hash_128());
        assert_ne!(h_a, mk_ans(CanonicalQueryAnswerBody::Rows { rows: vec![row_type_b] }, None).watch_hash_128());
        assert_ne!(h_a, mk_ans(CanonicalQueryAnswerBody::Rows { rows: vec![row_field_b] }, None).watch_hash_128());

        // `exact_f64_to_i64` boundary tests for BOTH Integer and Timestamp:
        // Use `matches!` (not `assert_eq!`) because `CanonicalValue::PartialEq` equates `Float(7.0) == Int(7)`.
        assert!(matches!(
            coerce_canonical_for_field(&CanonicalValue::Float(7.0), &FieldKind::Integer, &mut res_id).unwrap(),
            CanonicalValue::Int(7)
        ));
        assert!(matches!(
            coerce_canonical_for_field(&CanonicalValue::Float(i64::MIN as f64), &FieldKind::Integer, &mut res_id)
                .unwrap(),
            CanonicalValue::Int(v) if v == i64::MIN
        ));
        for bad in [7.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -1e20, i64::MAX as f64, 1e20] {
            let v = CanonicalValue::Float(bad);
            assert!(matches!(
                coerce_canonical_for_field(&v, &FieldKind::Integer, &mut res_id).unwrap(),
                CanonicalValue::Float(_)
            ));
            assert!(matches!(
                coerce_canonical_for_field(&v, &FieldKind::Timestamp, &mut res_id).unwrap(),
                CanonicalValue::Float(_)
            ));
        }
        assert_eq!(
            coerce_canonical_for_field(&CanonicalValue::Float(42.0), &FieldKind::Timestamp, &mut res_id).unwrap(),
            CanonicalValue::Timestamp { ms: 42, ns: 0 }
        );

        // Exact nesting depth boundary: depth == MAX_VALUE_DEPTH (64) succeeds, depth == 65 fails!
        let mut kind_ok = FieldKind::Integer;
        let mut val_ok = CanonicalValue::Int(1);
        for _ in 0..elmdb_wire::MAX_VALUE_DEPTH {
            kind_ok = FieldKind::List(Box::new(kind_ok));
            val_ok = CanonicalValue::Array(vec![val_ok]);
        }
        assert!(coerce_canonical_for_field(&val_ok, &kind_ok, &mut res_id).is_ok());
        let kind_too_deep = FieldKind::List(Box::new(kind_ok));
        let val_too_deep = CanonicalValue::Array(vec![val_ok]);
        assert_eq!(
            coerce_canonical_for_field(&val_too_deep, &kind_too_deep, &mut res_id).unwrap_err().code,
            ErrorCode::ValidationFailed
        );
    }

    #[test]
    fn stack5_fuzz_protocol_coerce_reaches_all_field_kinds_and_query_compile() {
        let schema = fuzz_representative_schema();
        let item = schema.type_by_name("Item").expect("Item type present");
        assert_eq!(item.fields().len(), 12, "representative schema must cover all 12 FieldKinds");
        assert_eq!(schema.indexes.len(), 6, "representative schema must cover all 6 IndexKinds");
        assert_eq!(schema.relations.len(), 1, "representative schema must include relation");

        // Arbitrary JSON input exercises direct `coerce_json_for_field` across every field of every type.
        let (coercions, q_ok_val) = fuzz_protocol_coerce_input(&schema, br#"42"#);
        assert_eq!(coercions, 13, "1 Target field + 12 Item fields must be coerced");
        assert!(!q_ok_val);

        // Valid `QuerySpec` targeting `"Item"` compiles through `compile_query_spec` -> `coerce_json_for_field`.
        let spec_json = serde_json::to_vec(&QuerySpec {
            source: QuerySource::Type { type_name: "Item".into(), include_trashed: false },
            steps: vec![QueryStep::Filter {
                expr: QueryFilter::And {
                    filters: vec![
                        QueryFilter::Eq { field: "i".into(), value: serde_json::json!(7) },
                        QueryFilter::Eq { field: "en".into(), value: serde_json::json!("a") },
                        QueryFilter::Eq { field: "rf".into(), value: serde_json::json!("target-1") },
                    ],
                },
            }],
            terminal: Some(QueryTerminal::Ids),
            explain: false,
        })
        .unwrap();
        let (spec_coercions, q_ok) = fuzz_protocol_coerce_input(&schema, &spec_json);
        assert_eq!(spec_coercions, 13);
        assert!(q_ok, "QuerySpec against representative schema must compile and reach coerce_json_for_field");

        // Invalid UTF-8 / non-JSON bytes do not panic and report 0 coercions.
        assert_eq!(fuzz_protocol_coerce_input(&schema, b"\xff\xfe"), (0, false));
    }

    #[test]
    fn single_pass_materialize_query_answer_matches_canonical_into_json_across_all_variants() {
        let mut schema = fuzz_representative_schema();
        let item_tid = schema.type_by_name("Item").unwrap().id;
        // Exercise full 3-tier resolution (Active > Extra > Archived(highest FieldId)), including:
        // - an unset active field (`unset_active`) with shadowed archived & extra values,
        // - an active field (`s`) shadowing both extra & archived entries of the same name,
        // - an extra field (`extra_wins`) shadowing an archived field,
        // - two archived fields with the same name (`dup_archived`), where higher FieldId wins,
        // - an unshadowed archived field (`old_field`).
        let archived_old_fid = FieldId(95);
        let archived_dup_low_fid = FieldId(96);
        let archived_dup_high_fid = FieldId(97);
        let archived_extra_wins_fid = FieldId(98);
        let archived_unset_active_fid = FieldId(99);
        let archived_s_fid = FieldId(100);
        let unset_active_fid = FieldId(101);
        let active_s_fid = schema.type_by_name("Item").unwrap().field_by_name("s").unwrap().id;
        if let Some(td) = schema.types.iter_mut().find(|t| t.id == item_tid) {
            for (id, name, archived) in [
                (archived_old_fid, "old_field", true),
                (archived_dup_low_fid, "dup_archived", true),
                (archived_dup_high_fid, "dup_archived", true),
                (archived_extra_wins_fid, "extra_wins", true),
                (archived_unset_active_fid, "unset_active", true),
                (archived_s_fid, "s", true),
                (unset_active_fid, "unset_active", false),
            ] {
                td.fields_mut().push(elmdb_engine::FieldDef {
                    id,
                    name: name.into(),
                    kind: FieldKind::String,
                    optional: true,
                    nullable: true,
                    archived,
                });
            }
        }

        let plan = compile_query_spec(
            &schema,
            &QuerySpec {
                source: QuerySource::Type { type_name: "Item".into(), include_trashed: false },
                steps: vec![],
                terminal: Some(QueryTerminal::Ids),
                explain: false,
            },
            |_| Ok(None),
        )
        .unwrap();

        let make_row = |tid: TypeId| {
            let mut fields = BTreeMap::new();
            fields.insert(active_s_fid, CanonicalValue::String("active-val".into()));
            fields.insert(archived_old_fid, CanonicalValue::String("archived-val".into()));
            // Poison refs (777..=781) on every shadowed tier: lookup errors if any loser is ever resolved!
            fields.insert(archived_dup_low_fid, CanonicalValue::EntityRef(777));
            fields.insert(archived_dup_high_fid, CanonicalValue::String("higher-archived".into()));
            fields.insert(archived_extra_wins_fid, CanonicalValue::EntityRef(778));
            fields.insert(archived_unset_active_fid, CanonicalValue::EntityRef(779));
            fields.insert(archived_s_fid, CanonicalValue::EntityRef(780));
            let mut extra = BTreeMap::new();
            extra.insert("s".into(), CanonicalValue::EntityRef(781));
            extra.insert("unset_active".into(), CanonicalValue::EntityRef(782));
            extra.insert("extra_wins".into(), CanonicalValue::String("from-extra".into()));
            extra.insert(
                "dyn_obj".into(),
                CanonicalValue::Object(vec![
                    ("n".into(), CanonicalValue::Null),
                    ("b".into(), CanonicalValue::Bool(true)),
                    ("i".into(), CanonicalValue::Int(-7)),
                    ("f".into(), CanonicalValue::float(2.5).unwrap()),
                    ("ts".into(), CanonicalValue::Timestamp { ms: 1_700_000_000_000, ns: 0 }),
                    ("bytes".into(), CanonicalValue::Bytes(vec![1, 2, 3])),
                    ("dangling".into(), CanonicalValue::DanglingRef("gone-1".into())),
                    ("ref_a".into(), CanonicalValue::EntityRef(10)),
                    ("ref_b".into(), CanonicalValue::EntityRef(10)),
                    ("arr".into(), CanonicalValue::Array(vec![CanonicalValue::EntityRef(20), CanonicalValue::Int(9)])),
                ]),
            );
            elmdb_query::ProjectedRow {
                key: EntityKey(1),
                id: "Item-1".into(),
                type_id: tid,
                trashed: false,
                fields,
                extra,
            }
        };

        // Unknown-type fallback row without poison refs (unknown types have no schema shadowing).
        let make_unknown_type_row = || {
            let mut fields = BTreeMap::new();
            fields.insert(active_s_fid, CanonicalValue::EntityRef(10));
            let mut extra = BTreeMap::new();
            extra.insert("k".into(), CanonicalValue::DanglingRef("d-unk".into()));
            elmdb_query::ProjectedRow {
                key: EntityKey(2),
                id: "Unknown-2".into(),
                type_id: TypeId(999),
                trashed: false,
                fields,
                extra,
            }
        };

        let make_variants = || -> Vec<QueryResult> {
            vec![
                QueryResult::Ids(vec![EntityKey(10), EntityKey(10), EntityKey(999)]),
                QueryResult::Rows(vec![make_row(item_tid), make_unknown_type_row()]),
                QueryResult::Hits(vec![elmdb_query::HitOutput {
                    key: EntityKey(10),
                    score: 1.25,
                    row: Some(make_row(item_tid)),
                    highlights: None,
                }]),
                QueryResult::Count(42),
                QueryResult::Exists(true),
                QueryResult::Sum(12.5),
                QueryResult::MinMax {
                    min: Some(CanonicalValue::EntityRef(10)),
                    max: Some(CanonicalValue::DanglingRef("d".into())),
                },
                QueryResult::GroupCounts(vec![(CanonicalValue::EntityRef(10), 3)]),
                QueryResult::Groups(vec![(CanonicalValue::String("g".into()), vec![EntityKey(10), EntityKey(20)])]),
                QueryResult::Degrees(vec![(EntityKey(10), 4)]),
                QueryResult::GraphGroups(vec![vec![EntityKey(10), EntityKey(20)]]),
                QueryResult::GraphTopo(elmdb_query::TopoResult { order: vec![EntityKey(10)], cycles: 0 }),
                QueryResult::GraphPpr(elmdb_query::PprResult {
                    scores: vec![(EntityKey(10), 0.75)],
                    converged: true,
                    iterations: 5,
                }),
            ]
        };

        let explain = elmdb_query::ExplainPlan::default();
        let resolve = |ek: EntityKey| -> Result<Option<String>> {
            match ek.0 {
                10 => Ok(Some("Target-10".into())),
                20 => Ok(Some("Target-20".into())),
                777..=782 => Err(ElmdbError::new(
                    ErrorCode::Internal,
                    format!("shadowed field ref {} must never be resolved", ek.0),
                )),
                _ => Ok(None),
            }
        };

        // Direct parity check against `elmdb_engine::resolve_row_fields_parts`.
        let sample = make_row(item_tid);
        let item_td = schema.type_by_id(item_tid).unwrap();
        let expected_canonical_fields = elmdb_engine::resolve_row_fields_parts(item_td, &sample.fields, &sample.extra);
        assert_eq!(expected_canonical_fields.get("s"), Some(&CanonicalValue::String("active-val".into())));
        assert_eq!(expected_canonical_fields.get("old_field"), Some(&CanonicalValue::String("archived-val".into())));
        assert_eq!(expected_canonical_fields.get("extra_wins"), Some(&CanonicalValue::String("from-extra".into())));
        assert_eq!(
            expected_canonical_fields.get("dup_archived"),
            Some(&CanonicalValue::String("higher-archived".into()))
        );
        assert!(
            !expected_canonical_fields.contains_key("unset_active"),
            "unset active field must not be resurrected from archived or extra"
        );

        let direct_inputs = make_variants();
        let canonical_inputs = make_variants();
        for (r1, r2) in direct_inputs.into_iter().zip(canonical_inputs) {
            let direct = materialize_query_answer(&schema, &plan, r1, Some(&explain), None, resolve).unwrap();
            let canon = materialize_query_answer_canonical(&schema, &plan, r2, Some(&explain), None, resolve).unwrap();
            if let CanonicalQueryAnswerBody::Rows { ref rows } = canon.body {
                assert_eq!(rows[0].fields.get("s"), Some(&CanonicalValue::String("active-val".into())));
                assert_eq!(rows[0].fields.get("old_field"), Some(&CanonicalValue::String("archived-val".into())));
                assert_eq!(rows[0].fields.get("extra_wins"), Some(&CanonicalValue::String("from-extra".into())));
                assert_eq!(rows[0].fields.get("dup_archived"), Some(&CanonicalValue::String("higher-archived".into())));
                assert!(!rows[0].fields.contains_key("unset_active"));
                assert_eq!(rows[0].fields.len(), expected_canonical_fields.len());
                if let Some(CanonicalValue::Object(entries)) = rows[0].fields.get("dyn_obj") {
                    assert!(entries.contains(&("dangling".into(), CanonicalValue::String("gone-1".into()))));
                    assert!(entries.contains(&("ref_a".into(), CanonicalValue::String("Target-10".into()))));
                }
            }
            let via_canon = canon.into_json();
            assert_eq!(serde_json::to_value(&direct).unwrap(), serde_json::to_value(&via_canon).unwrap());
        }
    }

    #[test]
    fn order_slice_offset_validation_and_zero_offset() {
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": { "Item": { "fields": { "n": { "type": "integer" } } } }
        }))
        .unwrap();
        let raw: elmdb_engine::RawSchema = (&schema).into();
        let compiled = elmdb_engine::CompiledSchema::compile(&raw, None).unwrap().0;

        let mk_spec = |after_cursor: Option<String>,
                       after_id: Option<String>,
                       after_score: Option<f64>,
                       after_value: Option<serde_json::Value>,
                       offset: Option<u64>| QuerySpec {
            source: QuerySource::Type { type_name: "Item".into(), include_trashed: false },
            steps: vec![QueryStep::OrderSlice {
                by: "id".into(),
                field: None,
                dir: "asc".into(),
                locale: None,
                after_id,
                after_score,
                after_value,
                after_cursor,
                offset,
                limit: Some(10),
            }],
            terminal: Some(QueryTerminal::Ids),
            explain: false,
        };

        // `offset` cannot combine with any cursor field (`afterCursor`, `afterId`, `afterScore`, `afterValue`).
        for (ac, ai, asc, av) in [
            (Some("tok".into()), None, None, None),
            (None, Some("id1".into()), None, None),
            (None, None, Some(1.0), None),
            (None, None, None, Some(serde_json::json!(1))),
        ] {
            let err = compile_query_spec(&compiled, &mk_spec(ac, ai, asc, av, Some(2)), &mut |_: &str| Ok(None))
                .expect_err("combining offset with cursor field must fail");
            assert_eq!(err.code, ErrorCode::InvalidArgument);
        }

        // `offset: Some(0)` compiles to `after: None` (kills `off > 0` -> `off >= 0`).
        let plan0 =
            compile_query_spec(&compiled, &mk_spec(None, None, None, None, Some(0)), &mut |_: &str| Ok(None)).unwrap();
        let elmdb_query::LogicalNode::Terminal { input, .. } = &plan0.root else { panic!("expected terminal") };
        let elmdb_query::LogicalNode::OrderSlice { after, .. } = input.as_ref() else { panic!("expected OrderSlice") };
        assert!(after.is_none(), "offset 0 must compile to after: None");

        // `offset: Some(1)` compiles to `after: Some(Cursor::Offset(1))` (kills `off > 0` -> `off > 1`).
        let plan1 =
            compile_query_spec(&compiled, &mk_spec(None, None, None, None, Some(1)), &mut |_: &str| Ok(None)).unwrap();
        let elmdb_query::LogicalNode::Terminal { input, .. } = &plan1.root else { panic!("expected terminal") };
        let elmdb_query::LogicalNode::OrderSlice { after, .. } = input.as_ref() else { panic!("expected OrderSlice") };
        assert_eq!(*after, Some(elmdb_query::Cursor::Offset(1)));

        // `offset: Some(5)` compiles to `after: Some(Cursor::Offset(5))`.
        let plan5 =
            compile_query_spec(&compiled, &mk_spec(None, None, None, None, Some(5)), &mut |_: &str| Ok(None)).unwrap();
        let elmdb_query::LogicalNode::Terminal { input, .. } = &plan5.root else { panic!("expected terminal") };
        let elmdb_query::LogicalNode::OrderSlice { after, .. } = input.as_ref() else { panic!("expected OrderSlice") };
        assert_eq!(*after, Some(elmdb_query::Cursor::Offset(5)));
    }

    #[test]
    fn stage3a_protocol_preview_fields_validates_string_and_auto_includes_mask() {
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "types": {
                "Item": {
                    "fields": {
                        "title": { "type": "string" },
                        "seq": { "type": "integer" }
                    }
                }
            }
        }))
        .unwrap();
        let raw: elmdb_engine::RawSchema = (&schema).into();
        let compiled = elmdb_engine::CompiledSchema::compile(&raw, None).unwrap().0;
        let td = compiled.type_by_name("Item").unwrap();
        let f_title = td.field_by_name("title").unwrap().id;
        let f_seq = td.field_by_name("seq").unwrap().id;

        // 1. Valid String previewField auto-includes `title` into explicit `fields: ["seq"]` FieldMask.
        let ok_spec = QuerySpec {
            source: QuerySource::Type { type_name: "Item".into(), include_trashed: false },
            steps: vec![],
            terminal: Some(QueryTerminal::Rows {
                fields: Some(vec!["seq".into()]),
                preview_fields: BTreeMap::from([("title".into(), 128)]),
            }),
            explain: false,
        };
        let plan = compile_query_spec(&compiled, &ok_spec, &mut |_: &str| Ok(None)).unwrap();
        let elmdb_query::LogicalNode::Terminal {
            terminal: elmdb_query::TerminalSpec::Rows { fields: Some(fm), preview_fields },
            ..
        } = &plan.root
        else {
            panic!("expected Rows terminal with FieldMask");
        };
        assert!(fm.contains(f_seq));
        assert!(fm.contains(f_title), "previewFields key must be auto-included in FieldMask");
        assert_eq!(preview_fields.get(&f_title), Some(&128));

        // 2. Non-String previewField rejected on BOTH typed (`QuerySource::Type`) and untyped (`QuerySource::Ids`)!
        let bad_typed = QuerySpec {
            source: QuerySource::Type { type_name: "Item".into(), include_trashed: false },
            steps: vec![],
            terminal: Some(QueryTerminal::Rows { fields: None, preview_fields: BTreeMap::from([("seq".into(), 64)]) }),
            explain: false,
        };
        assert_eq!(
            compile_query_spec(&compiled, &bad_typed, &mut |_: &str| Ok(None)).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        let bad_untyped = QuerySpec {
            source: QuerySource::Ids { ids: vec!["i1".into()] },
            steps: vec![],
            terminal: Some(QueryTerminal::Rows { fields: None, preview_fields: BTreeMap::from([("seq".into(), 64)]) }),
            explain: false,
        };
        assert_eq!(
            compile_query_spec(&compiled, &bad_untyped, &mut |_: &str| Ok(Some(EntityKey(1)))).unwrap_err().code,
            ErrorCode::InvalidArgument
        );

        // 3. `maxBytes == 0` rejected as InvalidArgument.
        let bad_zero = QuerySpec {
            source: QuerySource::Type { type_name: "Item".into(), include_trashed: false },
            steps: vec![],
            terminal: Some(QueryTerminal::Rows { fields: None, preview_fields: BTreeMap::from([("title".into(), 0)]) }),
            explain: false,
        };
        assert_eq!(
            compile_query_spec(&compiled, &bad_zero, &mut |_: &str| Ok(None)).unwrap_err().code,
            ErrorCode::InvalidArgument
        );

        // 4. `fuzz_decode_opaque_cursor` accepts valid encoded cursors and rejects invalid UTF-8 / garbage.
        let valid_tok = encode_opaque_cursor(&[0xA5u8; 16], &Cursor::EntityKey(EntityKey(42)));
        assert!(fuzz_decode_opaque_cursor(valid_tok.as_bytes()));
        assert!(!fuzz_decode_opaque_cursor(&[0xFF, 0xFE]));
        assert!(!fuzz_decode_opaque_cursor(b"ec1:notvalidhex"));
    }
}
