//! Unit tests for the Model derive's attribute parsing and type detection.

use super::{column_type_ident, expand};
use crate::model::attrs::container::{parse_container_attrs, CONTAINER_ATTR_KEYS};
use crate::model::attrs::field::{parse_field_attrs, FIELD_ATTR_KEYS};
use crate::model::fields::{check_bound_compatibility, decimal_spec, detect_field};
use crate::util::parse::ident_from_name;
use crate::util::types::{detect_type, DetectedKind};
use quote::quote;
use syn::DeriveInput;

mod field_attr_tests {
    use super::*;

    fn error_for(field: &syn::Field) -> Option<String> {
        let attrs = parse_field_attrs(field).unwrap();
        let kind = detect_field(field, &attrs).unwrap().kind;
        check_bound_compatibility(field, &attrs, kind)
            .err()
            .map(|e| e.to_string())
    }

    /// A `text_enum` field is text whatever its type, needs `max_length`,
    /// and refuses the knobs that only fit free text.
    #[test]
    fn text_enum_fields_are_text_and_refuse_free_text_knobs() {
        let f: syn::FieldsNamed = syn::parse_quote!({
            #[rustango(text_enum, max_length = 16)] a: Mode,
            #[rustango(text_enum, max_length = 16)] b: Option<Mode>,
            #[rustango(text_enum)] c: Mode,
            #[rustango(text_enum, max_length = 16, choices = "a")] d: Mode,
            #[rustango(text_enum, max_length = 16, blank)] e: Mode,
            #[rustango(text_enum, max_length = 16, citext)] g: Mode,
            #[rustango(text_enum, max_length = 16, validators = "email")] h: Mode,
            #[rustango(text_enum, max_length = 16, default = "draft")] i: Mode,
            #[rustango(text_enum, max_length = 16, default = "'draft'")] j: Mode,
        });
        let fields: Vec<syn::Field> = f.named.into_iter().collect();
        let attrs = parse_field_attrs(&fields[1]).unwrap();
        let det = detect_field(&fields[1], &attrs).unwrap();
        assert!(det.kind == DetectedKind::String && det.nullable);
        let errs: Vec<_> = fields.iter().map(error_for).collect();
        assert_eq!(errs[0], None);
        assert_eq!(errs[1], None);
        assert!(
            errs[2].as_deref().unwrap().contains("needs `max_length`"),
            "{errs:?}"
        );
        for (i, key) in [
            (3, "choices"),
            (4, "blank"),
            (5, "citext"),
            (6, "validators"),
        ] {
            let e = errs[i].as_deref().unwrap();
            assert!(e.contains(&format!("`{key}` does not apply")), "{e}");
        }
        assert!(
            errs[7].as_deref().unwrap().contains("quoted stored name"),
            "{errs:?}"
        );
        assert_eq!(errs[8], None);
        // Without the flag the enum is an unsupported type, with a hint.
        let ty: syn::Type = syn::parse_quote!(Mode);
        let e = detect_type(&ty).err().unwrap().to_string();
        assert!(e.contains("#[rustango(text_enum)]"), "{e}");
    }

    /// `citext`, `vector` and `geometry` on the wrong type are errors, not no-ops (#1937).
    #[test]
    fn type_specific_attrs_reject_other_types() {
        let f: syn::FieldsNamed = syn::parse_quote!({
            #[rustango(citext)] a: i64,
            #[rustango(vector(dims = 3))] b: String,
            #[rustango(geometry(srid = 4326))] c: String,
            #[rustango(citext)] d: String,
        });
        let errs: Vec<_> = f.named.iter().map(error_for).collect();
        assert!(errs[0].as_deref().unwrap().contains("citext"), "{errs:?}");
        assert!(errs[1].as_deref().unwrap().contains("vector"), "{errs:?}");
        assert!(errs[2].as_deref().unwrap().contains("geometry"), "{errs:?}");
        assert_eq!(errs[3], None);
    }

    /// `max_digits` / `decimal_places`: both, on a `Decimal`, `1 <= P <= 28`, `S <= P`.
    #[test]
    fn decimal_size_attrs_are_checked() {
        let f: syn::FieldsNamed = syn::parse_quote!({
            #[rustango(max_digits = 10, decimal_places = 2)] a: Decimal,
            #[rustango(max_digits = 28, decimal_places = 0)] b: Option<rust_decimal::Decimal>,
            #[rustango(max_digits = 10)] c: Decimal,
            #[rustango(decimal_places = 2)] d: Decimal,
            #[rustango(max_digits = 2, decimal_places = 3)] e: Decimal,
            #[rustango(max_digits = 29, decimal_places = 2)] g: Decimal,
            #[rustango(max_digits = 0, decimal_places = 0)] h: Decimal,
            #[rustango(max_digits = 10, decimal_places = 2)] i: f64,
        });
        let spec_for = |field: syn::Field| {
            let attrs = parse_field_attrs(&field).unwrap();
            let det = detect_field(&field, &attrs).unwrap();
            let wrapped = det.auto || det.fk_inner.is_some();
            decimal_spec(&field, &attrs, det.kind, wrapped).map_err(|e| e.to_string())
        };
        let got: Vec<_> = f.named.into_iter().map(spec_for).collect();
        assert_eq!(got[0], Ok(Some((10, 2))));
        assert_eq!(got[1], Ok(Some((28, 0))));
        for (i, want) in [
            (2, "go together"),
            (3, "go together"),
            (4, "greater than `max_digits = 2`"),
            (5, "1..=28"),
            (6, "1..=28"),
            (7, "only valid on `Decimal`"),
        ] {
            let e = got[i].as_ref().unwrap_err();
            assert!(e.contains(want), "{i}: {e}");
        }
    }

    /// `manager(ext)` emitted a trait nobody could add methods to; it is refused (#2132).
    #[test]
    fn manager_ext_is_refused() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "p", manager(ext = "PostManagerExt"))]
            struct Post { id: i64 }
        };
        let err = parse_container_attrs(&input).err().expect("refused");
        assert!(err.to_string().contains("#2132"), "{err}");
    }

    /// A temp table lives on its connection: no other database or schema.
    #[test]
    fn temporary_refuses_a_schema() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(temporary, table = "tmp_row", schema = "warehouse")]
            struct Row {
                #[rustango(primary_key)]
                id: i64,
            }
        };
        let err = expand(&input).err().expect("refused").to_string();
        assert!(
            err.contains("`temporary` cannot be combined with `schema`"),
            "{err}"
        );
    }

    /// `set_null` on a NOT NULL `ForeignKey<T>` would fail every parent delete.
    #[test]
    fn set_null_needs_an_optional_foreign_key() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "c")]
            struct Child {
                #[rustango(primary_key)] id: i64,
                #[rustango(on_delete = "set_null")] parent: ForeignKey<Parent>,
            }
        };
        let err = expand(&input).expect_err("refused");
        assert!(err.to_string().contains("set_null"), "{err}");
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "c")]
            struct Child {
                #[rustango(primary_key)] id: i64,
                #[rustango(on_delete = "set_null")] parent: Option<ForeignKey<Parent>>,
            }
        };
        assert!(expand(&input).is_ok());
    }

    /// `on` on a `ForeignKey` field is refused, naming the type to write.
    #[test]
    fn on_on_a_foreign_key_field_shows_the_col_type() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "c")]
            struct Child {
                #[rustango(primary_key)] id: i64,
                #[rustango(max_length = 8, on = "code")] shop: Option<ForeignKey<Shop, String>>,
            }
        };
        let err = expand(&input).expect_err("refused").to_string();
        assert!(
            err.contains("`ForeignKey<Shop, String, rustango::col!(Shop::code)>`"),
            "{err}"
        );
    }

    /// `col!` and the derive hash a field name the same way, `r#` or not.
    #[test]
    fn col_macro_and_derive_agree_on_the_field_hash() {
        use crate::util::parse::field_col_hash;
        let col = crate::col::expand_col(quote::quote!(Item::r#type)).to_string();
        let hash = field_col_hash("type");
        assert!(col.contains(&format!("{hash}u64")), "{col}");
        let derived = expand(&syn::parse_quote! {
            #[rustango(table = "i")]
            struct Item { #[rustango(primary_key)] id: i64, #[rustango(unique, max_length = 8)] r#type: String }
        })
        .unwrap()
        .to_string();
        assert!(
            derived.contains(&format!("__FieldCol < {hash}u64 > for Item")),
            "{derived}"
        );
    }

    /// Only key and `unique` fields are FK targets, so only they can be read
    /// through `FkTarget` (a plain `secret` field stays private).
    #[test]
    fn only_key_and_unique_fields_are_fk_targets() {
        use crate::util::parse::field_col_hash;
        let derived = expand(&syn::parse_quote! {
            #[rustango(table = "i")]
            struct Item {
                #[rustango(primary_key)] id: i64,
                #[rustango(unique, max_length = 8)] code: String,
                secret: String,
            }
        })
        .unwrap()
        .to_string();
        for (field, emitted) in [("id", true), ("code", true), ("secret", false)] {
            let hash = field_col_hash(field);
            assert_eq!(
                derived.contains(&format!("__FieldCol < {hash}u64 > for Item")),
                emitted,
                "{field}"
            );
        }
        assert_eq!(derived.matches("__ColumnGet for").count(), 2, "{derived}");
    }

    /// The same for `fk = "…"` / `o2o = "…"` on a plain column.
    #[test]
    fn set_null_needs_a_nullable_fk_column() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "c")]
            struct Child {
                #[rustango(primary_key)] id: i64,
                #[rustango(fk = "p", on_delete = "set_null")] parent_id: i64,
                #[rustango(o2o = "q", on_delete = "set_null")] other_id: Option<i64>,
            }
        };
        let err = expand(&input).expect_err("refused");
        assert!(err.to_string().contains("set_null"), "{err}");
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "c")]
            struct Child {
                #[rustango(primary_key)] id: i64,
                #[rustango(fk = "p", on_delete = "set_null")] parent_id: std::option::Option<i64>,
                #[rustango(o2o = "q", on_delete = "set_null")] other_id: ::core::option::Option<i64>,
                #[rustango(on_delete = "set_null")] parent: core::option::Option<ForeignKey<Parent>>,
            }
        };
        assert!(expand(&input).is_ok());
    }

    /// An index or `get_latest_by` naming no column is a compile error,
    /// one per name.
    #[test]
    fn unknown_index_columns_are_errors() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(
                table = "w",
                unique_together = "a, nope",
                index_together = "a, b_typo",
                index("missing"),
                get_latest_by = "-when_typo"
            )]
            struct W { #[rustango(primary_key)] id: i64, a: i64, b: i64 }
        };
        let err = expand(&input).expect_err("must not compile");
        let all: Vec<String> = err.into_iter().map(|e| e.to_string()).collect();
        for name in ["nope", "b_typo", "missing", "when_typo"] {
            assert!(
                all.iter().any(|m| m.contains(&format!("`{name}`"))),
                "{name}: {all:?}"
            );
        }
    }

    /// Real columns, field names for `get_latest_by` and expression
    /// indexes compile.
    #[test]
    fn known_index_columns_compile() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(
                table = "w",
                unique_together = "a, b_col",
                index("lower(a)"),
                get_latest_by = "-b"
            )]
            struct W {
                #[rustango(primary_key)] id: i64,
                a: i64,
                #[rustango(column = "b_col")] b: i64,
            }
        };
        expand(&input).expect("compiles");
    }

    /// A field may not take a frozen inherent method's name; the shortcut
    /// names (`count`, `exists`, `find` …) are free.
    #[test]
    fn frozen_method_names_are_refused_as_fields() {
        for name in ["save", "delete_on", "objects", "__rustango_pk"] {
            let field = syn::Ident::new(name, proc_macro2::Span::call_site());
            let input: DeriveInput = syn::parse_quote! {
                #[rustango(table = "m")]
                struct M {
                    #[rustango(primary_key)] id: i64,
                    #field: i64,
                }
            };
            let err = expand(&input).expect_err(name).to_string();
            assert!(err.contains(&format!("field `{name}`")), "{err}");
            assert!(err.contains("rustango::orm::signals"), "{err}");
        }
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "m")]
            struct M {
                #[rustango(primary_key)] id: i64,
                count: i64,
                exists: bool,
                find: i64,
                query: i64,
            }
        };
        expand(&input).expect("shortcut names are free");
    }

    /// Two FKs to one parent would emit the same reverse accessor twice.
    #[test]
    fn reverse_accessor_clash_names_related_name() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "m")]
            struct Message {
                #[rustango(primary_key)] id: i64,
                sender: ForeignKey<User>,
                recipient: ForeignKey<User>,
            }
        };
        let err = expand(&input).expect_err("refused");
        assert!(err.to_string().contains("related_name"), "{err}");
    }

    /// `related_name = "+"` emits no reverse accessor, so a parent from
    /// another crate, which cannot take an inherent impl, still derives.
    #[test]
    fn related_name_plus_skips_the_reverse_accessor() {
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(table = "m")]
            struct Message {
                #[rustango(primary_key)] id: i64,
                sender: ForeignKey<User>,
                #[rustango(related_name = "+")] recipient: ForeignKey<User>,
                #[rustango(related_name = "+")] owner: ForeignKey<other::Account>,
            }
        };
        let out = expand(&input).expect("derives").to_string();
        // Only `sender` adds `User::message_set`; the `+` FKs add none.
        assert_eq!(out.matches("fn message_set").count(), 1, "{out}");
        assert!(!out.contains("impl other :: Account {"), "{out}");
    }

    fn field_error(src: &str) -> Option<String> {
        let f: syn::FieldsNamed = syn::parse_str(&format!("{{ {src} }}")).unwrap();
        let field = f.named.into_iter().next().unwrap();
        match parse_field_attrs(&field) {
            Err(e) => Some(e.to_string()),
            Ok(_) => error_for(&field),
        }
    }

    /// Flag attrs take `= true` like `blank`; `= false` is refused by name.
    #[test]
    fn flag_attrs_accept_eq_true() {
        for key in [
            "primary_key",
            "unique",
            "soft_delete",
            "index",
            "auto_now",
            "auto_now_add",
        ] {
            let f: syn::FieldsNamed =
                syn::parse_str(&format!("{{ #[rustango({key} = true)] a: i64 }}")).unwrap();
            let field = f.named.into_iter().next().unwrap();
            assert!(parse_field_attrs(&field).is_ok(), "{key} = true");
            let err = field_error(&format!("#[rustango({key} = false)] a: i64")).unwrap();
            assert!(err.contains(&format!("`{key} = false`")), "{err}");
        }
        let f: syn::Field =
            syn::parse_quote!(#[rustango(primary_key = true, unique = true)] a: i64);
        let attrs = parse_field_attrs(&f).unwrap();
        assert!(attrs.primary_key && attrs.unique);
    }

    /// An unknown key is named, the nearest key suggested and the list shown.
    #[test]
    fn unknown_key_is_named_with_a_suggestion() {
        let err = field_error("#[rustango(max_lenght = 5)] a: String").unwrap();
        assert!(err.contains("`max_lenght`"), "{err}");
        assert!(err.contains("did you mean `max_length`"), "{err}");
        assert!(err.contains("Supported: column"), "{err}");
        let input: DeriveInput = syn::parse_quote! {
            #[rustango(tabel = "p")]
            struct P { id: i64 }
        };
        let err = parse_container_attrs(&input).err().unwrap().to_string();
        assert!(
            err.contains("`tabel`") && err.contains("did you mean `table`"),
            "{err}"
        );
        let err = field_error("#[rustango(zzzzzz)] a: i64").unwrap();
        assert!(!err.contains("did you mean"), "{err}");
    }

    /// The listed keys are the parsed keys; a stale list would mislead.
    #[test]
    fn listed_keys_are_all_known() {
        for key in FIELD_ATTR_KEYS {
            let err = field_error(&format!("#[rustango({key})] a: i64")).unwrap_or_default();
            assert!(!err.contains("unknown rustango field"), "{key}: {err}");
        }
        for key in CONTAINER_ATTR_KEYS {
            let input: DeriveInput =
                syn::parse_str(&format!("#[rustango({key})] struct P {{ id: i64 }}")).unwrap();
            let err = parse_container_attrs(&input)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(!err.contains("unknown rustango container"), "{key}: {err}");
        }
    }

    /// `default` is raw SQL: a bare word or a non-number on a numeric field is refused.
    #[test]
    fn default_shapes_only_sqlite_takes_are_refused() {
        for bad in [
            r#"#[rustango(default = "draft")] s: String"#,
            r#"#[rustango(default = "draft")] s: Option<String>"#,
            r#"#[rustango(default = "abc")] n: i32"#,
            r#"#[rustango(default = "'abc'")] n: i64"#,
            r#"#[rustango(default = "true")] n: i32"#,
            r#"#[rustango(default = "")] n: i32"#,
            r#"#[rustango(default = "'x'")] n: f64"#,
        ] {
            assert!(field_error(bad).is_some(), "{bad} must be refused");
        }
        let err = field_error(r#"#[rustango(default = "draft")] s: String"#).unwrap();
        assert!(err.contains(r#"default = "'draft'""#), "{err}");
        // Valid on Postgres alone, so the message says that, not "a column".
        let err = field_error(r#"#[rustango(default = "current_user")] s: String"#).unwrap();
        assert!(
            err.contains("Postgres only") && !err.contains("column"),
            "{err}"
        );
        for good in [
            r#"#[rustango(default = "'draft'")] s: String"#,
            r#"#[rustango(default = "")] s: String"#,
            r#"#[rustango(default = "now()")] s: String"#,
            r#"#[rustango(default = "CURRENT_TIMESTAMP")] s: String"#,
            r#"#[rustango(default = "NULL")] s: Option<String>"#,
            r#"#[rustango(default = "0")] n: i32"#,
            r#"#[rustango(default = "-1")] n: i64"#,
            r#"#[rustango(default = "'5'")] n: i64"#,
            r#"#[rustango(default = "(1 + 2)")] n: i64"#,
            r#"#[rustango(default = "1.5")] n: f64"#,
            r#"#[rustango(default = "true")] b: bool"#,
        ] {
            assert_eq!(field_error(good), None, "{good}");
        }
    }

    /// A raw ident derives names without `r#`; this used to panic (#1937).
    #[test]
    fn raw_idents_derive_plain_names() {
        let ident: syn::Ident = syn::parse_quote!(r#type);
        assert_eq!(column_type_ident(&ident).to_string(), "type_col");
        assert_eq!(ident_from_name("type", ident.span()).to_string(), "r#type");
    }
}

mod model_attr_name_tests {
    use super::*;

    fn container_error(item: proc_macro2::TokenStream) -> Option<String> {
        let input: DeriveInput = syn::parse2(item).unwrap();
        parse_container_attrs(&input).err().map(|e| e.to_string())
    }

    fn field_error(field: &proc_macro2::TokenStream) -> Option<String> {
        let f: syn::FieldsNamed = syn::parse2(quote!({ #field })).unwrap();
        let field = f.named.into_iter().next().unwrap();
        parse_field_attrs(&field).err().map(|e| e.to_string())
    }

    /// `#[rgo(...)]` reads exactly as `#[rustango(...)]`.
    #[test]
    fn rgo_is_read_like_rustango() {
        let long: DeriveInput = syn::parse_quote! {
            #[rustango(table = "t", display = "name")] struct S;
        };
        let short: DeriveInput = syn::parse_quote! {
            #[rgo(table = "t", display = "name")] struct S;
        };
        let (long, short) = (
            parse_container_attrs(&long).unwrap(),
            parse_container_attrs(&short).unwrap(),
        );
        assert_eq!(long.table, short.table);
        assert_eq!(short.table.as_deref(), Some("t"));
        assert_eq!(long.display.map(|d| d.0), short.display.map(|d| d.0));
    }

    #[test]
    fn mixing_names_on_one_item_or_field_is_refused() {
        let err = container_error(quote! {
            #[rustango(table = "t")] #[rgo(display = "name")] struct S;
        })
        .expect("a mix on an item must fail");
        assert!(
            err.contains("`#[rustango(...)]` and `#[rgo(...)]`"),
            "{err}"
        );
        let err = field_error(&quote! { #[rgo(primary_key)] #[rustango(column = "c")] a: i64 })
            .expect("a mix on a field must fail");
        assert!(
            err.contains("`#[rgo(...)]` and `#[rustango(...)]`"),
            "{err}"
        );
        // Either name repeated alone is fine.
        assert_eq!(
            container_error(quote! { #[rgo(table = "t")] #[rgo(display = "name")] struct S; }),
            None
        );
        assert_eq!(
            field_error(&quote! { #[rustango(primary_key)] #[rustango(column = "c")] a: i64 }),
            None
        );
    }

    /// A hint quotes the attribute under the name the user wrote.
    #[test]
    fn hints_use_the_written_name() {
        let err = container_error(quote! { #[rgo(table = "t", unique_together = "a")] struct S; })
            .expect("one column must fail");
        assert!(err.contains("#[rgo(unique)]"), "{err}");
        let err =
            container_error(quote! { #[rustango(table = "t", index_together = "a")] struct S; })
                .expect("one column must fail");
        assert!(err.contains("#[rustango(index)]"), "{err}");
    }
}
