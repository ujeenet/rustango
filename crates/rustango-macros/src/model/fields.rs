//! Per-field analysis: one `FieldInfo` per struct field, collected into `CollectedFields`.

use crate::model::attrs::field::{parse_field_attrs, FieldAttrs};
use crate::rustango_root;
use crate::util::parse::{ident_name, replace_self};
use crate::util::types::{
    auto_inner_type, cast_type, detect_type, generic_pair, option_inner, DetectedKind, DetectedType,
};
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{spanned::Spanned, Type, TypePath};

pub(crate) struct ColumnEntry {
    /// The struct field ident, used both for the inherent const name on
    /// the model and for the inner column type's name.
    pub(crate) ident: syn::Ident,
    /// The struct's field type, used as `Column::Value`.
    pub(crate) value_ty: Type,
    /// Rust-side field name (e.g. `"id"`).
    pub(crate) name: String,
    /// SQL-side column name (e.g. `"user_id"`).
    pub(crate) column: String,
    /// `#root::core::FieldType::I64` etc.
    pub(crate) field_type_tokens: TokenStream2,
    /// A bare or optional `Uuid` field; MySQL decodes it from text.
    pub(crate) uuid_column: bool,
    /// A decimal field, which sqlx-sqlite reads only through `FlatScalar`.
    pub(crate) decimal: Option<DecimalRead>,
    /// Primary key or `unique`: a `ForeignKey` may point at it.
    pub(crate) fk_target: bool,
}

/// How a decimal column is read back.
#[derive(Clone, Copy)]
pub(crate) enum DecimalRead {
    Plain,
    /// Declared `(max_digits, decimal_places)`: read at that scale.
    Sized(u32, u32),
}

impl ColumnEntry {
    /// `Result<field type, sqlx::Error>` of this column in a SQLite `row`.
    pub(crate) fn sqlite_read(&self, root: &TokenStream2, row: &TokenStream2) -> TokenStream2 {
        let (column, ty) = (&self.column, &self.value_ty);
        match self.decimal {
            None => quote!(#root::__rt::sql::try_get_returning_sqlite::<#ty>(#row, #column)),
            Some(DecimalRead::Plain) => {
                quote!(#root::__rt::sql::try_get_flat_sqlite::<#ty>(#row, #column))
            }
            Some(DecimalRead::Sized(p, s)) => quote! {
                #root::__rt::sql::try_get_flat_sqlite::<#ty>(#row, #column).map(|_v| {
                    #root::__rt::sql::FlatScalar::rescaled(
                        _v,
                        #root::__rt::core::DecimalSpec::new(#p, #s),
                    )
                })
            },
        }
    }
}

pub(crate) struct CollectedFields {
    pub(crate) field_schemas: Vec<TokenStream2>,
    pub(crate) from_row_inits: Vec<TokenStream2>,
    /// Aliased counterparts of `from_row_inits` — read columns via
    /// `format!("{prefix}__{col}")` aliases so a Model can be
    /// decoded from a `JOINed` row's projected target columns.
    pub(crate) from_aliased_row_inits: Vec<TokenStream2>,
    /// MySQL twins of `from_row_inits` / `from_aliased_row_inits`.
    pub(crate) from_row_inits_my: Vec<TokenStream2>,
    pub(crate) from_aliased_row_inits_my: Vec<TokenStream2>,
    /// By-position twins of `from_row_inits` / `from_row_inits_my`.
    pub(crate) from_row_inits_at: Vec<TokenStream2>,
    pub(crate) from_row_inits_at_my: Vec<TokenStream2>,
    /// Column type checks for the cells those inits read unchecked.
    pub(crate) type_checks_at: Vec<TokenStream2>,
    pub(crate) type_checks_at_my: Vec<TokenStream2>,
    /// Static column-name list — used by the simple insert path
    /// (no `Auto<T>` fields). Aligned with `insert_values`.
    pub(crate) insert_columns: Vec<TokenStream2>,
    /// Static `Into<SqlValue>` expressions, one per field. Aligned
    /// with `insert_columns`. Used by the simple insert path only.
    pub(crate) insert_values: Vec<TokenStream2>,
    /// Per-field push expressions for the dynamic (Auto-aware)
    /// insert path. Each statement either unconditionally pushes
    /// `(column, value)` or, for an `Auto<T>` field, conditionally
    /// pushes only when `Auto::Set(_)`. Built only when `has_auto`.
    pub(crate) insert_pushes: Vec<TokenStream2>,
    /// SQL columns for `RETURNING` — one per `Auto<T>` field. Empty
    /// when `has_auto == false`.
    pub(crate) returning_cols: Vec<TokenStream2>,
    /// `self.<field> = Row::try_get(&row, "<col>")?;` for each Auto
    /// field. Run after `insert_returning` to populate the model.
    pub(crate) auto_assigns: Vec<TokenStream2>,
    /// `(ident, column_literal, is_uuid)` for every Auto field. Used by
    /// the `bulk_insert` codegen to rebuild assigns against `_row_mut`
    /// instead of `self`.
    pub(crate) auto_field_idents: Vec<(syn::Ident, String, bool)>,
    /// `(ident, column)` for each `generated_as` field. Drives
    /// the PG/SQLite RETURNING refresh that decodes the DB-computed value
    /// back into the struct after insert (MySQL has no RETURNING → the
    /// field stays at its placeholder until the next read).
    pub(crate) generated_field_idents: Vec<(syn::Ident, String)>,
    /// First `Auto<T>` field the database fills, with its inner `T`: the
    /// MySQL `LAST_INSERT_ID()` target. Rust-filled ones never are.
    pub(crate) first_db_auto: Option<(syn::Ident, Type)>,
    /// Bulk-insert per-row pushes for **non-Auto fields only**. Used
    /// by the all-Auto-Unset bulk path (Auto cols dropped from
    /// `columns`).
    pub(crate) bulk_pushes_no_auto: Vec<TokenStream2>,
    /// Bulk-insert per-row pushes for **all fields including Auto**.
    /// Used by the all-Auto-Set bulk path (Auto col included with the
    /// caller-supplied value).
    pub(crate) bulk_pushes_all: Vec<TokenStream2>,
    /// Column-name literals for non-Auto fields only (paired with
    /// `bulk_pushes_no_auto`).
    pub(crate) bulk_columns_no_auto: Vec<TokenStream2>,
    /// Column-name literals for every field including Auto (paired
    /// with `bulk_pushes_all`).
    pub(crate) bulk_columns_all: Vec<TokenStream2>,
    /// Fills each unset [`Self::rust_filled_idents`] field of `_row` in place,
    /// so a mutable bulk insert hands the values back.
    pub(crate) bulk_fill_in_place: Vec<TokenStream2>,
    /// Rust-filled `Auto` fields (`default_uuid_v7`, `auto_now(_add)`).
    pub(crate) rust_filled_idents: Vec<syn::Ident>,
    /// `auto_now` fields: `upsert` stamps them before binding.
    pub(crate) auto_now_idents: Vec<syn::Ident>,
    /// `auto_now_add` columns: an upsert onto an existing row keeps the stored one.
    pub(crate) stamp_fields: Vec<(syn::Ident, String)>,
    /// `default_uuid_v7` fields: an `Unset` one gets a fresh id, so the
    /// upsert marks it `generated` for the MySQL key guard.
    pub(crate) uuid_v7_fields: Vec<(syn::Ident, String)>,
    /// `let _i_unset_<n> = matches!(rows[0].<auto_field>, Auto::Unset);`
    /// and the loop that asserts every row matches. One pair per Auto
    /// field. Empty when `has_auto == false`.
    pub(crate) bulk_auto_uniformity: Vec<TokenStream2>,
    /// Identifier of the first Auto field, used as the witness for
    /// "all rows agree on Set vs Unset". Set only when `has_auto`.
    pub(crate) first_auto_ident: Option<syn::Ident>,
    /// `true` if any field on the struct is `Auto<T>`.
    pub(crate) has_auto: bool,
    /// `true` when the primary-key field's Rust type is `Auto<T>`.
    /// Gates `save()` codegen — only Auto PKs let us infer
    /// insert-vs-update from the in-memory value.
    pub(crate) pk_is_auto: bool,
    /// `Assignment` constructors for every non-PK column. Drives the
    /// UPDATE branch of `save()`.
    pub(crate) update_assignments: Vec<TokenStream2>,
    /// Column name literals (`"col"`) for every non-PK, non-auto_now_add column.
    /// Drives the `ON CONFLICT ... DO UPDATE SET` clause in `upsert_on`.
    pub(crate) upsert_update_columns: Vec<TokenStream2>,
    pub(crate) primary_key: Option<(syn::Ident, String)>,
    pub(crate) column_entries: Vec<ColumnEntry>,
    /// Rust-side field names, in declaration order. Used to validate
    /// container attributes like `display = "…"`.
    pub(crate) field_names: Vec<String>,
    /// FK fields on this child model. Drives the reverse-relation
    /// helper emit — for each FK, the macro adds an inherent
    /// `<parent>::<child_table>_set(&self, executor) -> Vec<Self>`
    /// method on the parent type.
    pub(crate) fk_relations: Vec<FkRelation>,
    /// SQL column name of the `#[rustango(soft_delete)]` field, if
    /// the model has one. Drives emission of the `soft_delete_on` /
    /// `restore_on` inherent methods. At most one such column per
    /// model is allowed; `collect_fields` rejects duplicates.
    pub(crate) soft_delete_column: Option<String>,
    /// Rust field ident of the `#[rustango(soft_delete)]` field —
    /// companion to `soft_delete_column` for emitting predicates
    /// that need to read the field off `&self` (e.g. `trashed()`).
    pub(crate) soft_delete_field_ident: Option<syn::Ident>,
}

impl CollectedFields {
    /// Every `Auto` field, filled by the database or in Rust: what a write
    /// that failed must put back.
    pub(crate) fn auto_idents(&self) -> Vec<syn::Ident> {
        let from_db = self.auto_field_idents.iter().map(|(ident, _, _)| ident);
        from_db.chain(&self.rust_filled_idents).cloned().collect()
    }

    /// The entry of `column`, a column of this model.
    pub(crate) fn entry(&self, column: &str) -> &ColumnEntry {
        self.column_entries
            .iter()
            .find(|entry| entry.column == column)
            .expect("every column has its entry")
    }
}

#[derive(Clone)]
pub(crate) struct FkRelation {
    /// Inner type of `ForeignKey<T, K>` — the parent model. The reverse
    /// helper is emitted as `impl <ParentType> { … }`.
    pub(crate) parent_type: Type,
    /// Rust field ident of the FK. Its name is the key for `select_related`,
    /// prefetch and filters; the SQL column may differ.
    pub(crate) field_ident: syn::Ident,
    /// `K`'s underlying scalar kind — drives the `match SqlValue { … }`
    /// arm emitted by [`load_related_impl_tokens`]. `I64` for the
    /// default `ForeignKey<T>` (no explicit K); other kinds when the
    /// user wrote `ForeignKey<T, String>`, `ForeignKey<T, Uuid>`, etc.
    pub(crate) pk_kind: DetectedKind,
    /// `true` when the field is `Option<ForeignKey<T, K>>` (nullable
    /// FK column). Drives the `Some(...)` wrapping in `load_related`
    /// assignment and `.as_ref().map(...)` in the FK PK accessor so
    /// the codegen matches the field's declared shape.
    pub(crate) nullable: bool,
    /// `#[rustango(related_name = "...")]` per-FK reverse-accessor
    /// override. When set, the reverse helper picks this name instead
    /// of `default_related_name` / `<child_snake>_set`.
    pub(crate) related_name: Option<String>,
}

pub(crate) fn collect_fields(
    named: &syn::FieldsNamed,
    table: &str,
    struct_name: &syn::Ident,
) -> syn::Result<CollectedFields> {
    let model = OwnModel::of(table, struct_name);
    let root = rustango_root();
    let cap = named.named.len();
    let mut out = CollectedFields {
        field_schemas: Vec::with_capacity(cap),
        from_row_inits: Vec::with_capacity(cap),
        from_aliased_row_inits: Vec::with_capacity(cap),
        from_row_inits_my: Vec::with_capacity(cap),
        from_aliased_row_inits_my: Vec::with_capacity(cap),
        from_row_inits_at: Vec::with_capacity(cap),
        from_row_inits_at_my: Vec::with_capacity(cap),
        type_checks_at: Vec::with_capacity(cap),
        type_checks_at_my: Vec::with_capacity(cap),
        insert_columns: Vec::with_capacity(cap),
        insert_values: Vec::with_capacity(cap),
        insert_pushes: Vec::with_capacity(cap),
        returning_cols: Vec::new(),
        auto_assigns: Vec::new(),
        auto_field_idents: Vec::new(),
        generated_field_idents: Vec::new(),
        first_db_auto: None,
        bulk_pushes_no_auto: Vec::with_capacity(cap),
        bulk_pushes_all: Vec::with_capacity(cap),
        bulk_columns_no_auto: Vec::with_capacity(cap),
        bulk_columns_all: Vec::with_capacity(cap),
        bulk_fill_in_place: Vec::new(),
        rust_filled_idents: Vec::new(),
        auto_now_idents: Vec::new(),
        stamp_fields: Vec::new(),
        uuid_v7_fields: Vec::new(),
        bulk_auto_uniformity: Vec::new(),
        first_auto_ident: None,
        has_auto: false,
        pk_is_auto: false,
        update_assignments: Vec::with_capacity(cap),
        upsert_update_columns: Vec::with_capacity(cap),
        primary_key: None,
        column_entries: Vec::with_capacity(cap),
        field_names: Vec::with_capacity(cap),
        fk_relations: Vec::new(),
        soft_delete_column: None,
        soft_delete_field_ident: None,
    };

    // Field `i` is `SCHEMA.fields[i]`, which the by-position decoder relies on.
    for (index, field) in named.named.iter().enumerate() {
        let info = process_field(field, &model, index)?;
        out.field_names.push(ident_name(info.ident));
        out.field_schemas.push(info.schema);
        out.from_row_inits.push(info.from_row_init);
        out.from_aliased_row_inits.push(info.from_aliased_row_init);
        out.from_row_inits_my.push(info.from_row_init_my);
        out.from_row_inits_at.push(info.from_row_init_at);
        out.from_row_inits_at_my.push(info.from_row_init_at_my);
        out.type_checks_at.extend(info.type_check_at);
        out.type_checks_at_my.extend(info.type_check_at_my);
        out.from_aliased_row_inits_my
            .push(info.from_aliased_row_init_my);
        if let Some(parent_ty) = info.fk_inner.clone() {
            // `impl Self { … }` is not valid: name the model instead.
            let parent_ty = if model.is_self(&parent_ty) {
                syn::parse_quote!(#struct_name)
            } else {
                parent_ty
            };
            out.fk_relations.push(FkRelation {
                parent_type: parent_ty,
                field_ident: info.ident.clone(),
                pk_kind: info.fk_pk_kind,
                nullable: info.nullable,
                related_name: info.related_name.clone(),
            });
        }
        if info.soft_delete {
            if out.soft_delete_column.is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "only one field may be marked `#[rustango(soft_delete)]`",
                ));
            }
            out.soft_delete_column = Some(info.column.clone());
            out.soft_delete_field_ident = Some(info.ident.clone());
        }
        let column = info.column.as_str();
        let ident = info.ident;
        // Generated columns (`#[rustango(generated_as = "EXPR")]`)
        // skip every write path — Postgres recomputes the value
        // from EXPR. Push only the column-entry record (so typed
        // column constants still exist for filtering / projection)
        // and the schema literal (already pushed above) and move
        // on. No insert_columns/values, no insert_pushes, no
        // bulk_*, no update_assignments, no upsert_update_columns,
        // no returning_cols.
        if info.generated_as.is_some() {
            out.column_entries.push(ColumnEntry {
                ident: ident.clone(),
                value_ty: info.value_ty.clone(),
                name: ident_name(ident),
                column: info.column.clone(),
                field_type_tokens: info.field_type_tokens,
                uuid_column: info.uuid_column,
                decimal: info.decimal,
                fk_target: info.fk_target,
            });
            // Refresh the DB-computed value after insert on
            // RETURNING-capable backends. The column joins `returning_cols`
            // (so PG/SQLite `INSERT … RETURNING` includes it) and the
            // ident is recorded so the `AssignAutoPkPool` impl decodes it
            // back into the struct. MySQL has no `INSERT … RETURNING`, so
            // it keeps the placeholder until the next read.
            out.returning_cols.push(quote!(#column));
            out.generated_field_idents
                .push((ident.clone(), info.column.clone()));
            continue;
        }
        out.insert_columns.push(quote!(#column));
        out.insert_values.push(quote! {
            ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                ::core::clone::Clone::clone(&self.#ident)
            )
        });
        if info.auto {
            out.has_auto = true;
            if out.first_auto_ident.is_none() {
                out.first_auto_ident = Some(ident.clone());
            }
            // `default_uuid_v7` generates the PK Rust-side
            // before binding, so the value is already in
            // `self.#ident` after the insert_push — RETURNING is
            // redundant. Skip adding this column to returning_cols /
            // auto_assigns / auto_field_idents to avoid (a) an
            // unnecessary RETURNING column on every dialect, and (b)
            // the MySQL `LAST_INSERT_ID()` path that can only fill an
            // integer PK.
            // `auto_now_add` / `auto_now` join `default_uuid_v7` here
            // for the same reason: they are filled Rust-side below and
            // bound, so the value is already in `self` and RETURNING
            // would be a redundant column on every dialect.
            if !info.default_uuid_v7 && !info.auto_now_add && !info.auto_now {
                if out.first_db_auto.is_none() {
                    out.first_db_auto = auto_inner_type(info.value_ty)
                        .cloned()
                        .map(|ty| (ident.clone(), ty));
                }
                out.returning_cols.push(quote!(#column));
                out.auto_field_idents.push((
                    ident.clone(),
                    info.column.clone(),
                    info.fk_pk_kind == DetectedKind::Uuid,
                ));
                out.auto_assigns.push(quote! {
                    self.#ident = #root::__rt::sql::try_get_returning(_returning_row, #column)?;
                });
            }
            if info.default_uuid_v7 {
                // Rust-side UUIDv7 generation.
                // Auto::Unset → fill with `Uuid::now_v7()`
                // and bind; Auto::Set → bind the user's value. The
                // column is ALWAYS present in the INSERT statement —
                // no RETURNING / no DB DEFAULT needed.
                out.insert_pushes.push(quote! {
                    if matches!(&self.#ident, #root::__rt::sql::Auto::Unset) {
                        self.#ident = #root::__rt::sql::Auto::Set(
                            #root::__rt::uuid::Uuid::now_v7(),
                        );
                    }
                    if let #root::__rt::sql::Auto::Set(_v) = &self.#ident {
                        _columns.push(#column);
                        _values.push(::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(_v)
                        ));
                    }
                });
            } else if info.auto_now_add || info.auto_now {
                // Rust-side write timestamp, mirroring
                // `default_uuid_v7` above. `auto_now` has always bound
                // `Utc::now()` on UPDATE but not on INSERT, so the
                // first write of an `updated_at` took the DB default
                // while every later one took the clock — the same
                // column, filled two different ways.
                //
                // The default is the problem. `CREATE TABLE IF NOT
                // EXISTS` leaves an upgraded table's
                // `DEFAULT CURRENT_TIMESTAMP` in place, and SQLite's
                // ALTER TABLE grammar (RENAME/ADD/DROP) has no
                // statement that changes it — so every insert relying
                // on that default wrote the legacy shape forever, while
                // the migrate sweep converted the rows around it. The
                // column goes permanently mixed and `ORDER BY` inverts
                // the admin audit log.
                //
                // Binding it here makes the stale default unreachable
                // rather than trying to migrate it: the timestamp comes
                // from the application, not the database.
                out.insert_pushes.push(quote! {
                    if matches!(&self.#ident, #root::__rt::sql::Auto::Unset) {
                        self.#ident = #root::__rt::sql::Auto::Set(
                            #root::__rt::sql::__macro_internals::now_micros(),
                        );
                    }
                    if let #root::__rt::sql::Auto::Set(_v) = &self.#ident {
                        _columns.push(#column);
                        _values.push(::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(_v)
                        ));
                    }
                });
            } else {
                out.insert_pushes.push(quote! {
                    if let #root::__rt::sql::Auto::Set(_v) = &self.#ident {
                        _columns.push(#column);
                        _values.push(::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(_v)
                        ));
                    }
                });
            }
            // …except the timestamp columns, which must appear in BOTH
            // paths. The path is chosen by the *first* Auto
            // field — in practice the PK — so a bulk insert of rows
            // with an unset PK took the no-auto branch and dropped the
            // timestamp column, falling back to the DB default that
            // this change exists to stop depending on.
            //
            // `rows` is borrowed immutably here, so this fills per row
            // at push time rather than writing back into the struct. An
            // explicitly-Set value is still honoured; only `Unset`
            // takes the clock.
            // `default_uuid_v7` likewise: its column has no DB default.
            if info.default_uuid_v7 || info.auto_now_add || info.auto_now {
                out.rust_filled_idents.push(ident.clone());
            }
            if info.auto_now {
                out.auto_now_idents.push(ident.clone());
            } else if info.auto_now_add && !info.default_uuid_v7 {
                out.stamp_fields.push((ident.clone(), info.column.clone()));
            }
            if info.default_uuid_v7 {
                out.uuid_v7_fields
                    .push((ident.clone(), info.column.clone()));
            }
            let rust_fill = if info.default_uuid_v7 {
                Some(quote!(#root::__rt::uuid::Uuid::now_v7()))
            } else if info.auto_now_add || info.auto_now {
                Some(quote!(#root::__rt::sql::__macro_internals::now_micros()))
            } else {
                None
            };
            // Bulk: Auto fields appear in the all-Set path. An unset filled
            // field takes its fill there too, not NULL.
            out.bulk_columns_all.push(quote!(#column));
            if let Some(fill) = &rust_fill {
                let push = quote! {
                    _row_vals.push(::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        match &_row.#ident {
                            #root::__rt::sql::Auto::Set(_v) => ::core::clone::Clone::clone(_v),
                            #root::__rt::sql::Auto::Unset => #fill,
                        }
                    ));
                };
                out.bulk_columns_no_auto.push(quote!(#column));
                out.bulk_pushes_no_auto.push(push.clone());
                out.bulk_pushes_all.push(push);
            } else {
                out.bulk_pushes_all.push(quote! {
                    _row_vals.push(::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&_row.#ident)
                    ));
                });
            }
            if let Some(fill) = &rust_fill {
                out.bulk_fill_in_place.push(quote! {
                    if matches!(&_row.#ident, #root::__rt::sql::Auto::Unset) {
                        _row.#ident = #root::__rt::sql::Auto::Set(#fill);
                    }
                });
            }
            // Uniformity check: every row's Auto state must match the
            // first row's. Mixed Set/Unset within one bulk_insert is
            // rejected here so the column list stays consistent.
            // A filled field may be unset on any row, so it is exempt.
            let ident_clone = ident.clone();
            if rust_fill.is_none() {
                out.bulk_auto_uniformity.push(quote! {
                    for _r in rows.iter().skip(1) {
                        if matches!(_r.#ident_clone, #root::__rt::sql::Auto::Unset) != _first_unset {
                            return ::core::result::Result::Err(
                                #root::__rt::sql::ExecError::Sql(
                                    #root::__rt::sql::SqlError::BulkAutoMixed
                                )
                            );
                        }
                    }
                });
            }
        } else {
            out.insert_pushes.push(quote! {
                _columns.push(#column);
                _values.push(::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                    ::core::clone::Clone::clone(&self.#ident)
                ));
            });
            // Bulk: non-Auto fields appear in BOTH paths.
            out.bulk_columns_no_auto.push(quote!(#column));
            out.bulk_columns_all.push(quote!(#column));
            let push_expr = quote! {
                _row_vals.push(::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                    ::core::clone::Clone::clone(&_row.#ident)
                ));
            };
            out.bulk_pushes_no_auto.push(push_expr.clone());
            out.bulk_pushes_all.push(push_expr);
        }
        if info.primary_key {
            if out.primary_key.is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "only one field may be marked `#[rustango(primary_key)]`",
                ));
            }
            out.primary_key = Some((ident.clone(), info.column.clone()));
            if info.auto {
                out.pk_is_auto = true;
            }
        } else if info.auto_now_add {
            // Immutable post-insert: skip from UPDATE entirely.
        } else if info.auto_now {
            // `auto_now` columns: bind `chrono::Utc::now()` on every
            // UPDATE, and write it back so `self` matches the row.
            out.update_assignments.push(quote! {
                #root::__rt::core::Assignment::new(
                    #column,
                    {
                        let _now = #root::__rt::sql::__macro_internals::now_micros();
                        self.#ident = #root::__rt::sql::Auto::Set(_now);
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(_now)
                    },
                )
            });
            out.upsert_update_columns.push(quote!(#column));
        } else {
            out.update_assignments.push(quote! {
                #root::__rt::core::Assignment::new(
                    #column,
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#ident)
                    ),
                )
            });
            out.upsert_update_columns.push(quote!(#column));
        }
        out.column_entries.push(ColumnEntry {
            ident: ident.clone(),
            value_ty: info.value_ty.clone(),
            name: ident_name(ident),
            column: info.column.clone(),
            field_type_tokens: info.field_type_tokens,
            uuid_column: info.uuid_column,
            decimal: info.decimal,
            fk_target: info.fk_target,
        });
    }
    Ok(out)
}

#[allow(clippy::struct_excessive_bools)] // one flag per field property
pub(crate) struct FieldInfo<'a> {
    ident: &'a syn::Ident,
    column: String,
    primary_key: bool,
    /// `true` when the Rust type was `Auto<T>` — the INSERT path will
    /// skip this column when `Auto::Unset` and emit it under
    /// `RETURNING` so Postgres' sequence DEFAULT fills in the value.
    auto: bool,
    /// The original field type, e.g. `i64` or `Option<String>`. Emitted as
    /// the `Column::Value` associated type for typed-column tokens.
    value_ty: &'a Type,
    /// `FieldType` variant tokens (`#root::core::FieldType::I64`).
    field_type_tokens: TokenStream2,
    schema: TokenStream2,
    from_row_init: TokenStream2,
    /// Variant of [`Self::from_row_init`] that reads the column via
    /// `format!("{prefix}__{col}")` so a model can be decoded out of
    /// the aliased columns of a `JOINed` row. Drives the
    /// `Self::__rustango_from_aliased_row(row, prefix)` per-Model
    /// helper that `select_related` calls when stitching loaded FKs.
    from_aliased_row_init: TokenStream2,
    /// MySQL twins of the two inits above. They differ only for a UUID
    /// column, which MySQL keeps as `CHAR(36)` text.
    from_row_init_my: TokenStream2,
    from_aliased_row_init_my: TokenStream2,
    /// [`Self::from_row_init`] / [`Self::from_row_init_my`] reading column
    /// `index`; the rare `FlatScalar` cells stay by name.
    from_row_init_at: TokenStream2,
    from_row_init_at_my: TokenStream2,
    /// The once-per-result-set type check for a by-position cell, if any.
    type_check_at: Option<TokenStream2>,
    type_check_at_my: Option<TokenStream2>,
    /// A bare or optional `Uuid` field.
    uuid_column: bool,
    decimal: Option<DecimalRead>,
    /// Primary key or `unique`.
    fk_target: bool,
    /// Inner type from a `ForeignKey<T, K>` field, if any. The reverse-
    /// relation helper emit (`Author::<child>_set`) needs to know `T`
    /// to point the generated method at the right child model.
    fk_inner: Option<Type>,
    /// `K`'s scalar kind for a `ForeignKey<T, K>` field. Mirrors
    /// `kind` (since `ForeignKey` detection sets `kind` to K's
    /// underlying type) but stored separately for clarity at the
    /// `FkRelation` construction site, which only sees the FK's
    /// surface fields.
    fk_pk_kind: DetectedKind,
    /// `true` when the field is `Option<ForeignKey<T, K>>` rather than
    /// the bare `ForeignKey<T, K>`. Routes the `load_related` and
    /// `fk_pk_access` emitters to wrap assignments / accessors in
    /// `Some(...)` / `as_ref().map(...)` respectively, so a nullable
    /// FK column compiles end-to-end. The DDL writer reads this off
    /// the field schema (`nullable` flag); the macro just needs to
    /// keep the Rust-side codegen consistent.
    nullable: bool,
    /// `true` when this column was marked `#[rustango(auto_now)]` —
    /// `update_on` / `save_on` bind `chrono::Utc::now()` for this
    /// column instead of the user-supplied value, so `updated_at`
    /// always reflects the latest write without the caller having
    /// to remember to set it.
    auto_now: bool,
    /// `true` when this column was marked `#[rustango(auto_now_add)]`
    /// — the column is server-set on INSERT (DB DEFAULT) and
    /// **immutable** afterwards. `update_on` / `save_on` skip the
    /// column entirely so a stale `created_at` value in memory never
    /// rewrites the persisted timestamp.
    auto_now_add: bool,
    /// `true` when this column was marked `#[rustango(soft_delete)]`.
    /// Triggers emission of `soft_delete_on(executor)` and
    /// `restore_on(executor)` on the model's inherent impl. There is
    /// at most one such column per model — emission asserts this.
    soft_delete: bool,
    /// `Some` when this column was marked
    /// `#[rustango(generated_as = "EXPR")]`. The macro skips it from
    /// every INSERT and UPDATE path; the database recomputes the
    /// value from `EXPR`.
    generated_as: Option<String>,
    /// `true` when this column was marked
    /// `#[rustango(default_uuid_v7)]`. Routes `collect_fields` to
    /// emit an `insert_push` that auto-fills an `Auto::Unset` value
    /// with `Uuid::now_v7()` before binding, so the PK is generated
    /// Rust-side and the column is always present in the INSERT
    /// statement (no DB DEFAULT requirement).
    default_uuid_v7: bool,
    /// `Some` when this FK field carried `#[rustango(related_name =
    /// "...")]`. Threaded into [`FkRelation::related_name`] and
    /// consumed by [`reverse_helper_tokens`] to override the default
    /// `<child_snake>_set` accessor name.
    related_name: Option<String>,
}

/// The model a field belongs to, so a `ForeignKey<Self>` can name its own
/// table as a literal: `Self::SCHEMA` inside `SCHEMA` is a const cycle.
pub(crate) struct OwnModel<'a> {
    table: &'a str,
    name: &'a syn::Ident,
}

impl<'a> OwnModel<'a> {
    fn of(table: &'a str, name: &'a syn::Ident) -> Self {
        Self { table, name }
    }

    /// `ForeignKey<Self>` or `ForeignKey<TheModel>`.
    fn is_self(&self, ty: &syn::Type) -> bool {
        let syn::Type::Path(p) = ty else {
            return false;
        };
        p.qself.is_none()
            && p.path.segments.len() == 1
            && p.path.segments[0].arguments.is_empty()
            && (p.path.segments[0].ident == "Self" || p.path.segments[0].ident == *self.name)
    }
}

pub(crate) fn process_field<'a>(
    field: &'a syn::Field,
    model: &OwnModel<'_>,
    index: usize,
) -> syn::Result<FieldInfo<'a>> {
    let root = rustango_root();
    let attrs = parse_field_attrs(field)?;
    let ident = field
        .ident
        .as_ref()
        .ok_or_else(|| syn::Error::new(field.span(), "tuple structs are not supported"))?;
    let name = ident_name(ident);
    let column = attrs.column.clone().unwrap_or_else(|| name.clone());
    let primary_key = attrs.primary_key;
    let DetectedType {
        kind,
        nullable,
        auto: detected_auto,
        fk_inner,
    } = detect_field(field, &attrs)?;
    check_bound_compatibility(field, &attrs, kind)?;
    let decimal_spec = decimal_spec(field, &attrs, kind, detected_auto || fk_inner.is_some())?;
    let auto = detected_auto;
    // Mixin attributes piggyback on the existing `Auto<T>` skip-on-
    // INSERT path: the user must wrap the field in `Auto<T>`, which
    // marks the column as DB-default-supplied. The mixin attrs then
    // layer in the SQL default (`now()` / `gen_random_uuid()`) and,
    // for `auto_now`, force the value on UPDATE too.
    if attrs.auto_uuid {
        if kind != DetectedKind::Uuid {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(auto_uuid)]` requires the field type to be \
                 `Auto<uuid::Uuid>`",
            ));
        }
        if !detected_auto {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(auto_uuid)]` requires the field type to be \
                 wrapped in `Auto<...>` so the macro skips the column on \
                 INSERT and the DB DEFAULT (`gen_random_uuid()`) fires",
            ));
        }
    }
    if attrs.default_uuid_v7 {
        if kind != DetectedKind::Uuid {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(default_uuid_v7)]` requires the field type to be \
                 `Auto<uuid::Uuid>`",
            ));
        }
        if !detected_auto {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(default_uuid_v7)]` requires the field type to be \
                 wrapped in `Auto<...>` so the macro can detect the \
                 unset-vs-set state and fill a fresh UUIDv7 before INSERT",
            ));
        }
        if attrs.auto_uuid {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(default_uuid_v7)]` is mutually exclusive with \
                 `#[rustango(auto_uuid)]` — the former generates the UUID \
                 Rust-side, the latter relies on the DB's `gen_random_uuid()`. \
                 Pick one.",
            ));
        }
    }
    if attrs.auto_now_add || attrs.auto_now {
        if kind != DetectedKind::DateTime {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(auto_now_add)]` / `#[rustango(auto_now)]` require \
                 the field type to be `Auto<chrono::DateTime<chrono::Utc>>`",
            ));
        }
        if !detected_auto {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(auto_now_add)]` / `#[rustango(auto_now)]` require \
                 the field type to be wrapped in `Auto<...>` so the macro skips \
                 the column on INSERT and the DB DEFAULT (`now()`) fires",
            ));
        }
    }
    if attrs.soft_delete && !(kind == DetectedKind::DateTime && nullable) {
        return Err(syn::Error::new_spanned(
            field,
            "`#[rustango(soft_delete)]` requires the field type to be \
             `Option<chrono::DateTime<chrono::Utc>>`",
        ));
    }
    let is_mixin_auto =
        attrs.auto_uuid || attrs.default_uuid_v7 || attrs.auto_now_add || attrs.auto_now;
    if detected_auto && !primary_key && !is_mixin_auto {
        return Err(syn::Error::new_spanned(
            field,
            "`Auto<T>` is only valid on a `#[rustango(primary_key)]` field, \
             or on a field carrying one of `auto_uuid`, `auto_now_add`, or \
             `auto_now`",
        ));
    }
    if detected_auto && attrs.default.is_some() && !is_mixin_auto {
        return Err(syn::Error::new_spanned(
            field,
            "`#[rustango(default = \"…\")]` is redundant on an `Auto<T>` field — \
             SERIAL / BIGSERIAL already supplies a default sequence.",
        ));
    }
    if fk_inner.is_some() && primary_key {
        return Err(syn::Error::new_spanned(
            field,
            "`ForeignKey<T>` is not allowed on a primary-key field — \
             a row's PK is its own identity, not a reference to a parent.",
        ));
    }
    if attrs.generated_as.is_some() {
        if primary_key {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(generated_as = \"…\")]` is not allowed on a \
                 primary-key field — a PK must be writable so the row \
                 has an identity at INSERT time.",
            ));
        }
        if attrs.default.is_some() {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(generated_as = \"…\")]` cannot combine with \
                 `default = \"…\"` — Postgres rejects DEFAULT on \
                 generated columns. The expression IS the default.",
            ));
        }
        if detected_auto {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(generated_as = \"…\")]` is not allowed on \
                 an `Auto<T>` field — generated columns are computed \
                 by the DB, not server-assigned via a sequence. Use a \
                 plain Rust type (e.g. `f64`).",
            ));
        }
        if fk_inner.is_some() {
            return Err(syn::Error::new_spanned(
                field,
                "`#[rustango(generated_as = \"…\")]` is not allowed on a \
                 ForeignKey field.",
            ));
        }
    }
    let relation = relation_tokens(field, &attrs, fk_inner, model)?;
    let column_lit = column.as_str();
    // pgvector: the `vector(dims = N)` attribute supplies the
    // dimension that the bare `Vector` Rust type can't carry, so emit
    // `FieldType::Vector(N)` here rather than the `variant_tokens`
    // fallback of `Vector(0)`.
    let field_type_tokens = if kind == DetectedKind::Vector {
        let root = rustango_root();
        let dims = attrs.vector_dims.unwrap_or(0);
        quote!(#root::__rt::core::FieldType::Vector(#dims))
    } else if kind == DetectedKind::Geometry {
        // PostGIS: the `geometry(srid = N)` attribute supplies the
        // SRID that the bare `Point` Rust type can't carry, so emit
        // `FieldType::Geometry(N)` rather than the `Geometry(0)` fallback.
        let root = rustango_root();
        let srid = attrs.geometry_srid.unwrap_or(0);
        quote!(#root::__rt::core::FieldType::Geometry(#srid))
    } else {
        kind.variant_tokens()
    };
    let max_length = optional_u32(attrs.max_length);
    let decimal = match decimal_spec {
        Some((p, s)) => {
            quote!(::core::option::Option::Some(#root::__rt::core::DecimalSpec::new(#p, #s)))
        }
        None => quote!(::core::option::Option::None),
    };
    let min = optional_i64(attrs.min);
    let max = optional_i64(attrs.max);
    let default = optional_str(attrs.default.as_deref());

    let unique = attrs.unique;
    let generated_as = optional_str(attrs.generated_as.as_deref());
    let help_text = optional_str(attrs.help_text.as_deref());
    let choices = field_choices(field, &attrs);
    let text_enum_guard = text_enum_guard(field, &attrs);
    let db_comment = optional_str(attrs.db_comment.as_deref());
    let verbose_name = optional_str(attrs.verbose_name.as_deref());
    let editable = attrs.editable;
    let secret = match attrs.secret {
        Some(v) => quote!(::core::option::Option::Some(#v)),
        None => quote!(::core::option::Option::None),
    };
    let blank = attrs.blank;
    let case_insensitive = attrs.case_insensitive;
    // A path per name: one the runtime does not know fails to resolve.
    let validators = &attrs.validators;
    if attrs.on_delete.is_some() && attrs.fk.is_none() && attrs.o2o.is_none() && fk_inner.is_none()
    {
        return Err(syn::Error::new_spanned(
            field,
            "`#[rustango(on_delete = \"…\")]` requires a `ForeignKey<T>` field \
             or `fk = \"<table>\"` / `o2o = \"<table>\"` on the same field — it \
             has no meaning on a non-FK column.",
        ));
    }
    if attrs.on_delete.as_deref() == Some("set_null") && !nullable {
        return Err(syn::Error::new_spanned(
            field,
            "`on_delete = \"set_null\"` needs a nullable column: use \
             `Option<ForeignKey<T>>` or `Option<…>` (spelled out; a type \
             alias for `Option` is not seen).",
        ));
    }
    let fk_on_delete = match attrs.on_delete.as_deref() {
        None => quote!(::core::option::Option::None),
        Some(action) => {
            let variant = match action {
                "cascade" => quote!(Cascade),
                "restrict" => quote!(Restrict),
                "set_null" => quote!(SetNull),
                "set_default" => quote!(SetDefault),
                "no_action" => quote!(NoAction),
                // parse_field_attrs already validated this — guard against future drift.
                other => unreachable!("on_delete `{other}` should have been rejected at parse"),
            };
            quote!(::core::option::Option::Some(
                #root::__rt::core::OnDeleteAction::#variant
            ))
        }
    };
    let auto_now_flag = attrs.auto_now;
    let cast = match cast_type(&field.ty) {
        Some(ty) => quote!(::core::option::Option::Some(<#ty>::FIELD_CAST)),
        None => quote!(::core::option::Option::None),
    };
    // A sealed cast is always a credential: `secret = false` cannot opt it out.
    let sealed_guard = match (attrs.secret, cast_type(&field.ty)) {
        (Some(false), Some(ty)) => quote! {
            const _: () = ::core::assert!(
                !::core::matches!(<#ty>::FIELD_CAST, #root::__rt::core::FieldCast::Sealed),
                "`#[rustango(secret = false)]` on a sealed cast: it is always a credential",
            );
        },
        _ => quote!(),
    };
    let schema = quote! {{
        #sealed_guard
        #text_enum_guard
        #root::__rt::core::FieldSchema::from_parts(#root::__rt::core::FieldSchemaParts {
            name: #name,
            column: #column_lit,
            ty: #field_type_tokens,
            nullable: #nullable,
            primary_key: #primary_key,
            relation: #relation,
            max_length: #max_length,
            min: #min,
            max: #max,
            default: #default,
            auto: #auto,
            auto_now: #auto_now_flag,
            unique: #unique,
            generated_as: #generated_as,
            help_text: #help_text,
            choices: #choices,
            db_comment: #db_comment,
            verbose_name: #verbose_name,
            editable: #editable,
            blank: #blank,
            case_insensitive: #case_insensitive,
            fk_on_delete: #fk_on_delete,
            validators: &[ #( #root::__rt::core::__validator_names::#validators ),* ],
            cast: #cast,
            secret: #secret,
            decimal: #decimal,
        })
    }};

    // sqlx-sqlite has no `Decimal` decode: it goes through `FlatScalar`'s cell.
    let decimal_column = kind == DetectedKind::Decimal && !detected_auto && fk_inner.is_none();
    // A sized one reads at its scale on every backend.
    let (from_row_init, from_aliased_row_init) = if let Some((p, s)) = decimal_spec {
        let spec = quote!(#root::__rt::core::DecimalSpec::new(#p, #s));
        (
            quote! { #ident: #root::__rt::sql::try_get_flat_scaled(row, #column_lit, #spec)? },
            quote! {
                #ident: #root::__rt::sql::try_get_flat_scaled(
                    row,
                    #root::__rt::core::joins::joined_label(prefix, #column_lit).as_str(),
                    #spec,
                )?
            },
        )
    } else if decimal_column {
        (
            quote! { #ident: #root::__rt::sql::try_get_flat(row, #column_lit)? },
            quote! {
                #ident: #root::__rt::sql::try_get_flat(
                    row,
                    #root::__rt::core::joins::joined_label(prefix, #column_lit).as_str(),
                )?
            },
        )
    } else {
        (
            quote! { #ident: #root::__rt::sql::sqlx::Row::try_get(row, #column_lit)? },
            quote! {
                #ident: #root::__rt::sql::sqlx::Row::try_get(
                    row,
                    #root::__rt::core::joins::joined_label(prefix, #column_lit).as_str(),
                )?
            },
        )
    };
    // `Auto<Uuid>` and `ForeignKey<_, Uuid>` decode through their own
    // MySQL impls; a bare or optional `Uuid` needs `FlatScalar`'s cell.
    let uuid_column = kind == DetectedKind::Uuid && !detected_auto && fk_inner.is_none();
    let (from_row_init_my, from_aliased_row_init_my) = if uuid_column {
        (
            quote! { #ident: #root::__rt::sql::try_get_flat_my(row, #column_lit)? },
            quote! {
                #ident: #root::__rt::sql::try_get_flat_my(
                    row,
                    #root::__rt::core::joins::joined_label(prefix, #column_lit).as_str(),
                )?
            },
        )
    } else {
        (from_row_init.clone(), from_aliased_row_init.clone())
    };
    let (from_row_init_at, type_check_at) = if decimal_spec.is_some() || decimal_column {
        (from_row_init.clone(), None)
    } else {
        let i = proc_macro2::Literal::usize_unsuffixed(index);
        let ty = &field.ty;
        (
            quote! { #ident: #root::__rt::sql::try_get_at(row, at, #i, #column_lit)? },
            Some(quote! { #root::__rt::sql::column_takes::<_, #ty>(row, #i) }),
        )
    };
    let (from_row_init_at_my, type_check_at_my) = if uuid_column {
        (from_row_init_my.clone(), None)
    } else {
        (from_row_init_at.clone(), type_check_at.clone())
    };

    Ok(FieldInfo {
        ident,
        column,
        primary_key,
        auto,
        value_ty: &field.ty,
        field_type_tokens,
        schema,
        from_row_init,
        from_aliased_row_init,
        from_row_init_my,
        from_aliased_row_init_my,
        from_row_init_at,
        from_row_init_at_my,
        type_check_at,
        type_check_at_my,
        uuid_column,
        decimal: match decimal_spec {
            Some((p, s)) => Some(DecimalRead::Sized(p, s)),
            None => decimal_column.then_some(DecimalRead::Plain),
        },
        fk_target: primary_key || attrs.unique,
        fk_inner: fk_inner.cloned(),
        fk_pk_kind: kind,
        nullable,
        auto_now: attrs.auto_now,
        auto_now_add: attrs.auto_now_add,
        soft_delete: attrs.soft_delete,
        generated_as: attrs.generated_as.clone(),
        default_uuid_v7: attrs.default_uuid_v7,
        related_name: attrs.related_name.clone(),
    })
}

pub(crate) fn check_bound_compatibility(
    field: &syn::Field,
    attrs: &FieldAttrs,
    kind: DetectedKind,
) -> syn::Result<()> {
    if attrs.text_enum {
        check_text_enum_attrs(field, attrs)?;
    }
    if attrs.max_length.is_some() && kind != DetectedKind::String {
        return Err(syn::Error::new_spanned(
            field,
            "`max_length` is only valid on `String` fields (or `Option<String>`)",
        ));
    }
    // These were silently dropped on the wrong type.
    if attrs.case_insensitive && kind != DetectedKind::String {
        return Err(syn::Error::new_spanned(
            field,
            "`citext` is only valid on `String` fields (or `Option<String>`)",
        ));
    }
    if attrs.vector_dims.is_some() && kind != DetectedKind::Vector {
        return Err(syn::Error::new_spanned(
            field,
            "`vector(dims = …)` is only valid on a pgvector `Vector` field",
        ));
    }
    if attrs.geometry_srid.is_some() && kind != DetectedKind::Geometry {
        return Err(syn::Error::new_spanned(
            field,
            "`geometry(srid = …)` is only valid on a PostGIS `Point` field",
        ));
    }
    if attrs.choices.is_some() && kind != DetectedKind::String {
        return Err(syn::Error::new_spanned(
            field,
            "`choices` is only valid on `String` fields (or `Option<String>`) — \
             integer-valued enumerations should be modeled with a Rust enum and \
             custom (de)serializer for now",
        ));
    }
    // They run only on string values, so elsewhere they would never fire.
    if !attrs.validators.is_empty() && kind != DetectedKind::String {
        return Err(syn::Error::new_spanned(
            field,
            "`validators` is only valid on `String` fields (or `Option<String>`)",
        ));
    }
    if (attrs.min.is_some() || attrs.max.is_some()) && !kind.is_integer() {
        return Err(syn::Error::new_spanned(
            field,
            "`min` / `max` are only valid on integer fields (`i32`, `i64`, optionally Option-wrapped)",
        ));
    }
    if let (Some(min), Some(max)) = (attrs.min, attrs.max) {
        if min > max {
            return Err(syn::Error::new_spanned(
                field,
                format!("`min` ({min}) is greater than `max` ({max})"),
            ));
        }
    }
    if let Some(default) = &attrs.default {
        check_default_expr(default, kind).map_err(|msg| syn::Error::new_spanned(field, msg))?;
    }
    Ok(())
}

/// `(P, S)` from `max_digits` / `decimal_places`: both or neither, on a
/// plain `Decimal`, with `1 <= P <= 28` (all `rust_decimal` holds) and `S <= P`.
pub(crate) fn decimal_spec(
    field: &syn::Field,
    attrs: &FieldAttrs,
    kind: DetectedKind,
    wrapped: bool,
) -> syn::Result<Option<(u32, u32)>> {
    let err = |msg: String| Err(syn::Error::new_spanned(field, msg));
    let (p, s) = match (attrs.max_digits, attrs.decimal_places) {
        (None, None) => return Ok(None),
        (Some(p), Some(s)) => (p, s),
        _ => {
            return err(
                "`max_digits` and `decimal_places` go together: set both, as in \
                 `#[rustango(max_digits = 10, decimal_places = 2)]`"
                    .into(),
            )
        }
    };
    if kind != DetectedKind::Decimal || wrapped {
        return err(
            "`max_digits` / `decimal_places` are only valid on `Decimal` fields \
             (or `Option<Decimal>`)"
                .into(),
        );
    }
    if !(1..=28).contains(&p) {
        return err(format!(
            "`max_digits = {p}` is out of range: it must be 1..=28, the digits a `Decimal` holds"
        ));
    }
    if s > p {
        return err(format!(
            "`decimal_places = {s}` is greater than `max_digits = {p}`"
        ));
    }
    Ok(Some((p, s)))
}

/// What a `text_enum` field refuses: the enum owns its values, so form
/// knobs over free text do not apply, and MySQL needs a bounded column.
pub(crate) fn check_text_enum_attrs(field: &syn::Field, attrs: &FieldAttrs) -> syn::Result<()> {
    let refused = [
        (
            attrs.choices.is_some(),
            "choices",
            "the choices come from the enum's variants",
        ),
        (attrs.blank, "blank", "an empty value names no variant"),
        (
            attrs.case_insensitive,
            "citext",
            "reads match the stored name exactly",
        ),
        (
            !attrs.validators.is_empty(),
            "validators",
            "the enum already limits the values",
        ),
        (
            attrs.fk.is_some() || attrs.o2o.is_some(),
            "fk",
            "an enum is not a reference",
        ),
    ];
    if let Some((_, key, why)) = refused.iter().find(|(on, _, _)| *on) {
        return Err(syn::Error::new_spanned(
            field,
            format!("`{key}` does not apply to a `text_enum` field: {why}"),
        ));
    }
    if attrs.max_length.is_none() {
        return Err(syn::Error::new_spanned(
            field,
            "a `text_enum` field needs `max_length`, at least its longest stored value \
             (MySQL cannot index an unbounded column)",
        ));
    }
    if let Some(default) = &attrs.default {
        if text_enum_default_value(default).is_none() {
            return Err(syn::Error::new_spanned(
                field,
                format!(
                    "`default = \"{default}\"` on a `text_enum` field must be a quoted \
                     stored name, e.g. `default = \"'draft'\"`"
                ),
            ));
        }
    }
    Ok(())
}

/// The stored name a `text_enum` default spells: `'draft'` → `draft`.
pub(crate) fn text_enum_default_value(default: &str) -> Option<&str> {
    default
        .trim()
        .strip_prefix('\'')?
        .strip_suffix('\'')
        .filter(|v| !v.is_empty() && !v.contains('\''))
}

/// Compile-time checks on a `text_enum` field, against the enum's `VARIANTS`.
pub(crate) fn text_enum_guard(field: &syn::Field, attrs: &FieldAttrs) -> TokenStream2 {
    if !attrs.text_enum {
        return quote!();
    }
    let root = rustango_root();
    let ty = option_inner(&field.ty).unwrap_or(&field.ty);
    let fname = field.ident.as_ref().map(ident_name).unwrap_or_default();
    let max_length = attrs.max_length.unwrap_or(0) as usize;
    let too_short = format!(
        "field `{fname}`: `max_length` is shorter than the longest stored value of its `TextEnum`"
    );
    let default_check = attrs
        .default
        .as_deref()
        .and_then(text_enum_default_value)
        .map(|v| {
            let msg = format!("field `{fname}`: `default` names no variant of its `TextEnum`");
            quote! {
                const _: () = ::core::assert!(
                    #root::__rt::core::text_enum::has_value(<#ty as #root::__rt::core::TextEnum>::VARIANTS, #v),
                    #msg,
                );
            }
        });
    quote! {
        const _: () = ::core::assert!(
            <#ty as #root::__rt::core::TextEnum>::MAX_LEN <= #max_length,
            #too_short,
        );
        #default_check
    }
}

/// `FieldSchema::choices` for a field: the enum's `(value, label)` pairs
/// on a `text_enum` field, else the `choices` attribute.
pub(crate) fn field_choices(field: &syn::Field, attrs: &FieldAttrs) -> TokenStream2 {
    if !attrs.text_enum {
        return optional_choices(attrs.choices.as_deref());
    }
    let root = rustango_root();
    let ty = option_inner(&field.ty).unwrap_or(&field.ty);
    quote!({
        const N: usize = <#ty as #root::__rt::core::TextEnum>::VARIANTS.len();
        const PAIRS: [(&str, &str); N] = #root::__rt::core::text_enum::choices::<#ty, N>();
        const CHOICES: &[(&str, &str)] = &PAIRS;
        ::core::option::Option::Some(CHOICES)
    })
}

/// SQL words a `default` may be on its own; any other bare word is a
/// column reference, which Postgres and MySQL refuse in a DEFAULT.
pub(crate) const DEFAULT_KEYWORDS: &[&str] = &[
    "NULL",
    "TRUE",
    "FALSE",
    "CURRENT_TIMESTAMP",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "LOCALTIMESTAMP",
    "LOCALTIME",
];

/// `default` is raw SQL. Refuse the shapes only SQLite accepts: a bare
/// word (read as a column on PG/MySQL) and a non-numeric literal on a
/// numeric field.
pub(crate) fn check_default_expr(default: &str, kind: DetectedKind) -> Result<(), String> {
    let expr = default.trim();
    let is_word = expr.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && expr
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ');
    let upper = expr.to_ascii_uppercase();
    if is_word && ["CURRENT_USER", "SESSION_USER", "USER"].contains(&upper.as_str()) {
        return Err(format!(
            "`default = \"{expr}\"` works on Postgres only: MySQL refuses it as a default \
             and SQLite stores the text `{expr}`; set the value in code instead"
        ));
    }
    if is_word && !DEFAULT_KEYWORDS.contains(&upper.as_str()) {
        return Err(format!(
            "`default = \"{expr}\"` is raw SQL, so `{expr}` is read as a column name; \
             for the text '{expr}' write `default = \"'{expr}'\"`"
        ));
    }
    let numeric = kind.is_integer()
        || matches!(
            kind,
            DetectedKind::F32 | DetectedKind::F64 | DetectedKind::Decimal
        );
    if numeric {
        let unquoted = expr
            .strip_prefix('\'')
            .and_then(|e| e.strip_suffix('\''))
            .unwrap_or(expr);
        let is_number = if kind.is_integer() {
            unquoted.parse::<i64>().is_ok()
        } else {
            unquoted.parse::<f64>().is_ok_and(f64::is_finite)
        };
        // Keep expressions (`(1 + 2)`, `abs(-1)`) and NULL; refuse a
        // literal that is no number. `""` renders as `''`.
        let is_literal = is_word || expr.is_empty() || expr.starts_with('\'');
        if is_literal && !is_number && upper != "NULL" {
            return Err(format!(
                "`default = \"{expr}\"` is not a number, but the field is numeric"
            ));
        }
    }
    Ok(())
}

pub(crate) fn optional_u32(value: Option<u32>) -> TokenStream2 {
    if let Some(v) = value {
        quote!(::core::option::Option::Some(#v))
    } else {
        quote!(::core::option::Option::None)
    }
}

pub(crate) fn optional_i64(value: Option<i64>) -> TokenStream2 {
    if let Some(v) = value {
        quote!(::core::option::Option::Some(#v))
    } else {
        quote!(::core::option::Option::None)
    }
}

pub(crate) fn optional_str(value: Option<&str>) -> TokenStream2 {
    if let Some(v) = value {
        quote!(::core::option::Option::Some(#v))
    } else {
        quote!(::core::option::Option::None)
    }
}

pub(crate) fn optional_choices(pairs: Option<&[(String, String)]>) -> TokenStream2 {
    let Some(pairs) = pairs else {
        return quote!(::core::option::Option::None);
    };
    let entries = pairs.iter().map(|(v, l)| quote!((#v, #l)));
    quote!(::core::option::Option::Some(&[#(#entries),*]))
}

pub(crate) fn relation_tokens(
    field: &syn::Field,
    attrs: &FieldAttrs,
    fk_inner: Option<&syn::Type>,
    model: &OwnModel<'_>,
) -> syn::Result<TokenStream2> {
    let root = rustango_root();
    let table = model.table;
    if let Some(inner) = fk_inner {
        if attrs.fk.is_some() || attrs.o2o.is_some() {
            return Err(syn::Error::new_spanned(
                field,
                "`ForeignKey<T>` already declares the FK target via the type parameter — \
                 remove the `fk = \"…\"` / `o2o = \"…\"` attribute.",
            ));
        }
        if let Some(on) = attrs.on.as_deref() {
            return Err(syn::Error::new_spanned(
                field,
                format!(
                    "`on` does not apply to a `ForeignKey` field; name the target column in its type: \
                     `ForeignKey<{inner}, {key}, rustango::col!({inner}::{on})>` (the field name, not the SQL column)",
                    inner = quote!(#inner),
                    key = fk_key_type(&field.ty),
                ),
            ));
        }
        // The column comes from the field type's `On`; reading it is also
        // the check that `K` fits that column.
        // The schema sits in a nested `const`, where `Self` is not in scope.
        let field_ty = &field.ty;
        let ty = replace_self(quote!(#field_ty), model.name);
        let on = quote!(<#ty as #root::__rt::sql::__FkField>::COLUMN);
        // `Self::SCHEMA` inside its own initializer would be a cycle.
        let to = if model.is_self(inner) {
            quote!(#table)
        } else {
            quote!(<#inner as #root::__rt::core::Model>::SCHEMA.table)
        };
        return Ok(quote! {
            ::core::option::Option::Some(#root::__rt::core::Relation::fk(#to, #on))
        });
    }
    match (&attrs.fk, &attrs.o2o) {
        (Some(_), Some(_)) => Err(syn::Error::new_spanned(
            field,
            "`fk` and `o2o` are mutually exclusive",
        )),
        (Some(to), None) => {
            let on = attrs.on.as_deref().unwrap_or("id");
            // Self-FK sentinel — `#[rustango(fk = "self")]` resolves to
            // the model's own table. Threaded as a literal string at
            // macro-expansion time to sidestep the const-eval cycle
            // that `Self::SCHEMA.table` would create when referenced
            // inside Self::SCHEMA's own initializer.
            let resolved = if to == "self" { table } else { to };
            Ok(quote! {
                ::core::option::Option::Some(#root::__rt::core::Relation::fk(#resolved, #on))
            })
        }
        (None, Some(to)) => {
            let on = attrs.on.as_deref().unwrap_or("id");
            let resolved = if to == "self" { table } else { to };
            Ok(quote! {
                ::core::option::Option::Some(#root::__rt::core::Relation::o2o(#resolved, #on))
            })
        }
        (None, None) => {
            if attrs.on.is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "`on` requires `fk` or `o2o`",
                ));
            }
            Ok(quote!(::core::option::Option::None))
        }
    }
}

/// `K` of a `ForeignKey<T, K>` field (or its `Option`), for error text.
fn fk_key_type(ty: &Type) -> String {
    let ty = option_inner(ty).unwrap_or(ty);
    let key = match ty {
        Type::Path(TypePath { path, qself: None }) => path
            .segments
            .last()
            .and_then(|last| generic_pair(ty, &last.arguments, "ForeignKey").ok())
            .and_then(|(_, key)| key),
        _ => None,
    };
    key.map_or_else(|| "i64".to_owned(), |k| quote!(#k).to_string())
}

/// The one place a field's kind is decided: a `text_enum` field is text
/// whatever its type, so `detect_type` never sees the enum.
pub(crate) fn detect_field<'a>(
    field: &'a syn::Field,
    attrs: &FieldAttrs,
) -> syn::Result<DetectedType<'a>> {
    if !attrs.text_enum {
        return detect_type(&field.ty);
    }
    let (inner, nullable) = match option_inner(&field.ty) {
        Some(inner) => (inner, true),
        None => (&field.ty, false),
    };
    let wrapper = match inner {
        Type::Path(TypePath { path, qself: None }) => {
            path.segments.last().map(|s| s.ident.to_string())
        }
        _ => None,
    };
    if let Some(w @ ("Option" | "Auto" | "ForeignKey" | "Cast")) = wrapper.as_deref() {
        return Err(syn::Error::new_spanned(
            &field.ty,
            format!("`text_enum` takes the enum itself or `Option<Enum>`, not `{w}<…>`"),
        ));
    }
    Ok(DetectedType {
        kind: DetectedKind::String,
        nullable,
        auto: false,
        fk_inner: None,
    })
}
