//! Golden expansion snapshots: one fixture per attribute family, expanded
//! through the internal `expand*` fns and pretty-printed, so any change to
//! emitted code shows up as a reviewable diff.
//!
//! `RUSTANGO_BLESS=1` rewrites the snapshots; `RUSTANGO_BLESS_COUNTS=1` also
//! rewrites `line_counts.txt`, the baseline the growth guard compares with.

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

/// Which macro a fixture runs through.
enum Kind {
    Model,
    Form,
    Serializer,
    ViewSet,
    TextEnum,
    /// `Q!(..)` input tokens.
    Q,
    /// `embed_migrations!(..)` input tokens.
    EmbedMigrations,
    /// `embed_static!(..)` input tokens.
    EmbedStatic,
    /// `#[main(args)]` on the item.
    Main(TokenStream2),
    /// `#[data_step(args)]` on the item.
    DataStep(TokenStream2),
}

struct Fixture {
    name: &'static str,
    kind: Kind,
    input: TokenStream2,
}

/// Growth allowed over the blessed line count before the guard fails.
const GROWTH_PERCENT: usize = 10;

fn fixtures() -> Vec<Fixture> {
    use Kind::*;
    let f = |name, kind, input| Fixture { name, kind, input };
    vec![
        // ---- #[derive(Model)]: container attributes ----
        f(
            "model_minimal",
            Model,
            quote! {
                #[rustango(table = "snap_minimal", display = "name", app = "snap")]
                pub struct Minimal {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(max_length = 64)]
                    pub name: String,
                }
            },
        ),
        f(
            "model_rgo_name",
            Model,
            quote! {
                #[rgo(table = "snap_rgo")]
                pub struct RgoNamed {
                    #[rgo(primary_key)]
                    pub id: i64,
                }
            },
        ),
        f(
            "model_metadata",
            Model,
            quote! {
                #[rustango(
                    table = "snap_meta",
                    verbose_name = "Meta row",
                    verbose_name_plural = "Meta rows",
                    db_table_comment = "metadata fixture",
                    get_latest_by = "-created_at",
                    default_related_name = "metas",
                    base_manager_name = "MetaManagerExt",
                    required_db_vendor = "postgres",
                    required_db_features = "listen_notify, json_path",
                    default_order = "-created_at, id",
                    managed = false
                )]
                pub struct Meta {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    pub created_at: chrono::DateTime<chrono::Utc>,
                }
            },
        ),
        f(
            "model_scope_access",
            Model,
            quote! {
                #[rustango(table = "snap_plan", scope = "registry", access = "admin_only")]
                pub struct Plan {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(max_length = 32)]
                    pub code: String,
                }
            },
        ),
        f(
            "model_own_pages",
            Model,
            quote! {
                #[rustango(table = "snap_own", access = "own_pages")]
                pub struct Own {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                }
            },
        ),
        f(
            "model_permissions",
            Model,
            quote! {
                #[rustango(
                    table = "snap_perm",
                    permissions,
                    extra_permissions = "approve:Can approve, archive:Can archive",
                    default_permissions = "view,change"
                )]
                pub struct Perm {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                }
            },
        ),
        f(
            "model_admin",
            Model,
            quote! {
                #[rustango(
                    table = "snap_admin",
                    admin(
                        list_display = "title, status",
                        list_display_links = "title",
                        search_fields = "title",
                        search_help_text = "Search titles",
                        readonly_fields = "created_at",
                        list_filter = "status",
                        list_per_page = 50,
                        ordering = "-created_at, title",
                        actions = "publish_selected",
                        actions_on_top = true,
                        actions_on_bottom = false,
                        date_hierarchy = "created_at",
                        prepopulated_fields = "slug:title",
                        raw_id_fields = "owner_id",
                        autocomplete_fields = "owner_id",
                        list_select_related = "owner_id",
                        formfield_overrides = "body:textarea",
                        fieldsets = "Main:title, slug, body | Meta:status, created_at, owner_id"
                    )
                )]
                pub struct AdminRow {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(max_length = 200)]
                    pub title: String,
                    #[rustango(max_length = 200)]
                    pub slug: String,
                    pub body: String,
                    #[rustango(max_length = 16)]
                    pub status: String,
                    pub created_at: chrono::DateTime<chrono::Utc>,
                    #[rustango(fk = "snap_user", on = "id")]
                    pub owner_id: i64,
                }
            },
        ),
        f(
            "model_audit",
            Model,
            quote! {
                #[rustango(table = "snap_audited", audit(track = "title, body"))]
                pub struct Audited {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(max_length = 200)]
                    pub title: String,
                    pub body: String,
                }
            },
        ),
        f(
            "model_managers_scopes",
            Model,
            quote! {
                #[rustango(
                    table = "snap_scoped",
                    manager_fn = "active",
                    global_scope(name = "live", apply = live_only)
                )]
                pub struct Scoped {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    pub active: bool,
                }
            },
        ),
        f(
            "model_constraints",
            Model,
            quote! {
                #[rustango(
                    table = "snap_constrained",
                    unique_together = "tenant_id, slug",
                    unique_together(columns = "tenant_id, code", name = "snap_tc_uniq"),
                    index_together = "tenant_id, created_at",
                    index("slug, created_at"),
                    unique_when(columns = "slug", condition = "slug <> ''", include = "code"),
                    index_when(columns = "code", condition = "code IS NOT NULL", name = "snap_code_idx"),
                    check(name = "snap_qty_ck", expr = "qty >= 0"),
                    exclude(name = "snap_no_overlap", using = "gist", elements = "tenant_id WITH =", where = "qty > 0")
                )]
                pub struct Constrained {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    pub tenant_id: i64,
                    #[rustango(max_length = 64)]
                    pub slug: String,
                    #[rustango(max_length = 64)]
                    pub code: Option<String>,
                    pub qty: i32,
                    pub created_at: chrono::DateTime<chrono::Utc>,
                }
            },
        ),
        f(
            "model_view",
            Model,
            quote! {
                #[rustango(table = "snap_big_orders", view)]
                pub struct BigOrder {
                    #[rustango(primary_key)]
                    pub id: i64,
                    pub total: i64,
                }
            },
        ),
        f(
            "model_proxy",
            Model,
            quote! {
                #[rustango(table = "snap_minimal", proxy)]
                pub struct MinimalProxy {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(max_length = 64)]
                    pub name: String,
                }
            },
        ),
        f(
            "model_temporary",
            Model,
            quote! {
                #[rustango(table = "tmp_snap_scratch", temporary)]
                pub struct Scratch {
                    #[rustango(primary_key)]
                    pub id: i64,
                    pub score: f64,
                }
            },
        ),
        f(
            "model_schema",
            Model,
            quote! {
                #[rustango(table = "snap_far", schema = "warehouse", managed = false)]
                pub struct Far {
                    #[rustango(primary_key)]
                    pub id: i64,
                }
            },
        ),
        f(
            "model_order_with_respect_to",
            Model,
            quote! {
                #[rustango(table = "snap_section_item", order_with_respect_to = "section_id")]
                pub struct SectionItem {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(fk = "snap_section", on = "id")]
                    pub section_id: i64,
                }
            },
        ),
        // ---- relations ----
        f(
            "model_fk_o2o",
            Model,
            quote! {
                #[rustango(table = "snap_comment")]
                pub struct Comment {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(on_delete = "cascade", related_name = "comments")]
                    pub post: ForeignKey<Post>,
                    pub parent: Option<ForeignKey<Comment>>,
                    #[rustango(fk = "snap_user", on = "id", on_delete = "set_null")]
                    pub author_id: Option<i64>,
                    #[rustango(o2o = "snap_profile", on = "id")]
                    pub profile_id: i64,
                }
            },
        ),
        f(
            "model_m2m",
            Model,
            quote! {
                #[rustango(
                    table = "snap_post",
                    m2m(name = "tags", to = "snap_tag", through = "snap_post_tag", src = "post_id", dst = "tag_id")
                )]
                pub struct Post {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                }
            },
        ),
        f(
            "model_through",
            Model,
            quote! {
                #[rustango(
                    table = "snap_country",
                    through(
                        name = "posts",
                        far = "Post",
                        far_fk_column = "author_id",
                        intermediate = "User",
                        intermediate_fk_column = "country_id"
                    )
                )]
                pub struct Country {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                }
            },
        ),
        f(
            "model_reverse_has",
            Model,
            quote! {
                #[rustango(
                    table = "snap_rh_post",
                    reverse_has(name = "comments", child = "Comment", child_fk_column = "post_id")
                )]
                pub struct RhPost {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                }
            },
        ),
        f(
            "model_generic_relations",
            Model,
            quote! {
                #[rustango(
                    table = "snap_activity",
                    generic_fk(name = "target", ct_column = "target_ct_id", pk_column = "target_pk"),
                    generic_has(name = "notes", child = "Note", ct_column = "ct_id", pk_column = "obj_pk"),
                    generic_m2m(name = "labels", to = "snap_label", through = "snap_labelled", ct_column = "ct_id", pk_column = "obj_pk", related_column = "label_id")
                )]
                pub struct Activity {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    pub target_ct_id: i64,
                    pub target_pk: i64,
                }
            },
        ),
        f(
            "model_fk_composite",
            Model,
            quote! {
                #[rustango(
                    table = "snap_pair_link",
                    fk_composite(name = "pair_fk", to = "snap_pair_target", from = ("left_ref", "right_ref"), on = ("a_id", "b_id"))
                )]
                pub struct PairLink {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    pub left_ref: i64,
                    pub right_ref: i64,
                }
            },
        ),
        // ---- #[derive(Model)]: field attributes and types ----
        f(
            "model_field_types",
            Model,
            quote! {
                #[rustango(table = "snap_types")]
                pub struct Types {
                    #[rustango(primary_key)]
                    pub id: Auto<i32>,
                    pub a_i16: i16,
                    pub a_i64: Option<i64>,
                    pub a_f32: f32,
                    pub a_f64: Option<f64>,
                    pub a_bool: bool,
                    pub a_text: String,
                    pub a_dt: chrono::DateTime<chrono::Utc>,
                    pub a_date: chrono::NaiveDate,
                    pub a_time: Option<chrono::NaiveTime>,
                    pub a_uuid: uuid::Uuid,
                    pub a_json: serde_json::Value,
                    pub a_bytes: Vec<u8>,
                    pub a_tags: Array<String>,
                    pub a_ints: Array<i64>,
                    pub a_span: Range<i32>,
                    pub a_hstore: HStore,
                }
            },
        ),
        f(
            "model_field_scalars",
            Model,
            quote! {
                #[rustango(table = "snap_scalars")]
                pub struct Scalars {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(column = "full_name", max_length = 120, help_text = "Shown", verbose_name = "Name", db_comment = "the name", blank)]
                    pub name: String,
                    #[rustango(min = 0, max = 150, default = "18")]
                    pub age: i32,
                    #[rustango(max_length = 8, choices = "a:Alpha, b:Beta", unique)]
                    pub code: String,
                    #[rustango(max_length = 200, citext, validators = "email", index)]
                    pub email: String,
                    #[rustango(max_length = 128, secret, editable = false)]
                    pub token: String,
                    #[rustango(generated_as = "age * 2")]
                    pub doubled: i32,
                    #[rustango(max_length = 64, index(unique, name = "snap_slug_idx"))]
                    pub slug: String,
                }
            },
        ),
        f(
            "model_decimal",
            Model,
            quote! {
                #[rustango(table = "snap_money")]
                pub struct Money {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(max_digits = 12, decimal_places = 2)]
                    pub amount: rust_decimal::Decimal,
                    #[rustango(max_digits = 6, decimal_places = 3)]
                    pub rate: Option<rust_decimal::Decimal>,
                }
            },
        ),
        f(
            "model_pk_auto_uuid",
            Model,
            quote! {
                #[rustango(table = "snap_session")]
                pub struct Session {
                    #[rustango(auto_uuid)]
                    pub id: Auto<uuid::Uuid>,
                    #[rustango(max_length = 64)]
                    pub token: String,
                }
            },
        ),
        f(
            "model_pk_uuid_v7",
            Model,
            quote! {
                #[rustango(table = "snap_event")]
                pub struct Event {
                    #[rustango(default_uuid_v7)]
                    pub id: Auto<uuid::Uuid>,
                    pub payload: serde_json::Value,
                }
            },
        ),
        f(
            "model_auto_now",
            Model,
            quote! {
                #[rustango(table = "snap_stamped")]
                pub struct Stamped {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(auto_now_add)]
                    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
                    #[rustango(auto_now)]
                    pub updated_at: Auto<chrono::DateTime<chrono::Utc>>,
                }
            },
        ),
        f(
            "model_soft_delete",
            Model,
            quote! {
                #[rustango(table = "snap_archive")]
                pub struct ArchiveNote {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    pub note: String,
                    #[rustango(soft_delete)]
                    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
                }
            },
        ),
        f(
            "model_text_enum_field",
            Model,
            quote! {
                #[rustango(table = "snap_task")]
                pub struct Task {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(text_enum, max_length = 16, default = "'draft'")]
                    pub status: Status,
                    #[rustango(text_enum, max_length = 16)]
                    pub prev: Option<Status>,
                }
            },
        ),
        f(
            "model_vector_geometry",
            Model,
            quote! {
                #[rustango(table = "snap_place")]
                pub struct Place {
                    #[rustango(primary_key)]
                    pub id: Auto<i64>,
                    #[rustango(vector(dims = 3))]
                    pub embedding: Vector,
                    #[rustango(geometry(srid = 4326))]
                    pub location: Point,
                }
            },
        ),
        // ---- other derives ----
        f(
            "form",
            Form,
            quote! {
                #[form(validate = "check_all")]
                pub struct SignupForm {
                    #[form(min_length = 1, max_length = 64, clean = "trim_name")]
                    pub name: String,
                    #[form(min = 0, max = 150)]
                    pub age: i32,
                    pub score: f64,
                    pub active: bool,
                    pub email: Option<String>,
                }
            },
        ),
        f(
            "serializer_fields",
            Serializer,
            quote! {
                #[serializer(model = Post, validate = "cross_check")]
                pub struct PostSerializer {
                    #[serializer(read_only)]
                    pub id: i64,
                    #[serializer(max_length = 200, min_length = 1, validate = "check_title")]
                    pub title: String,
                    #[serializer(source = "body")]
                    pub text: String,
                    #[serializer(write_only)]
                    pub password: String,
                    #[serializer(skip)]
                    pub extra: Option<String>,
                    #[serializer(method = "word_count")]
                    pub words: i64,
                    #[serializer(min = 0, max = 10)]
                    pub rank: i32,
                }
            },
        ),
        f(
            "serializer_relations",
            Serializer,
            quote! {
                #[serializer(model = Comment)]
                pub struct CommentSerializer {
                    pub id: i64,
                    #[serializer(nested)]
                    pub post: PostSerializer,
                    #[serializer(nested(strict))]
                    pub parent: Option<ParentSerializer>,
                    #[serializer(many = ReplySerializer)]
                    pub replies: Vec<ReplySerializer>,
                    #[serializer(slug = "name")]
                    pub author: String,
                }
            },
        ),
        f(
            "serializer_serde",
            Serializer,
            quote! {
                #[serializer(model = Post)]
                #[serde(rename_all = "camelCase")]
                pub struct WirePost {
                    pub post_id: i64,
                    #[serde(rename = "headline")]
                    pub title: String,
                    #[serde(skip)]
                    pub hidden: String,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    pub summary: Option<String>,
                    #[serde(skip_serializing)]
                    pub internal: String,
                    #[serde(skip_deserializing)]
                    pub computed: String,
                }
            },
        ),
        f(
            "viewset_full",
            ViewSet,
            quote! {
                #[viewset(
                    model = Post,
                    serializer = PostSerializer,
                    fields = "id, title, body, author_id",
                    filter_fields = "author_id",
                    search_fields = "title, body",
                    ordering = "-id",
                    page_size = 20,
                    filter_backend = OwnerOnly,
                    permissions(list = "post.view", retrieve = "post.view", create = "post.add", update = "post.change", destroy = "post.delete")
                )]
                pub struct PostViewSet;
            },
        ),
        f(
            "viewset_read_only",
            ViewSet,
            quote! {
                #[viewset(model = Post, fields = "id, title", read_only)]
                pub struct PostReadViewSet;
            },
        ),
        f(
            "viewset_allow_anonymous",
            ViewSet,
            quote! {
                #[viewset(model = Post, fields = "id, title", allow_anonymous)]
                pub struct PostOpenViewSet;
            },
        ),
        f(
            "text_enum",
            TextEnum,
            quote! {
                #[text_enum(rename_all = "snake_case")]
                pub enum Status {
                    Draft,
                    #[text_enum(rename = "live", label = "Published", alias = "published")]
                    Live,
                    InReview,
                }
            },
        ),
        f("q", Q, quote! { User.email__icontains = "alice" }),
        f(
            "embed_migrations",
            EmbedMigrations,
            quote! { "tests/snapshots/fixtures/migrations" },
        ),
        f(
            "embed_static",
            EmbedStatic,
            quote! { "tests/snapshots/fixtures/static" },
        ),
        f(
            "main_default",
            Main(quote! {}),
            quote! {
                async fn main() -> Result<(), Box<dyn std::error::Error>> { Ok(()) }
            },
        ),
        f(
            "main_args",
            Main(quote! { flavor = "current_thread", logging = false, stack_size = 16777216 }),
            quote! {
                async fn main() { run().await }
            },
        ),
        f(
            "data_step",
            DataStep(quote! { app = "accounts", id = "move_address_v1" }),
            quote! {
                impl MoveAddressV1 {
                    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult { Ok(batch.done()) }
                    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult { Ok(batch.done()) }
                }
            },
        ),
    ]
}

/// Snapshot file stem; the serializer derive emits more with `openapi` on.
fn variant_name(fx: &Fixture) -> String {
    if matches!(fx.kind, Kind::Serializer) && cfg!(feature = "openapi") {
        format!("{}.openapi", fx.name)
    } else {
        fx.name.to_owned()
    }
}

fn expand_fixture(fx: &Fixture) -> String {
    let input = fx.input.clone();
    let derive = |input: TokenStream2| -> syn::DeriveInput {
        syn::parse2(input).unwrap_or_else(|e| panic!("{}: bad fixture: {e}", fx.name))
    };
    let out = match &fx.kind {
        Kind::Model => crate::expand(&derive(input)),
        Kind::Form => crate::expand_form(&derive(input)),
        Kind::Serializer => crate::expand_serializer(&derive(input)),
        Kind::ViewSet => crate::expand_viewset(&derive(input)),
        Kind::TextEnum => crate::text_enum::expand(&derive(input)),
        Kind::Q => crate::expand_q(input).map(|e| quote! { fn __snapshot() { let _ = #e; } }),
        Kind::EmbedMigrations => crate::expand_embed_migrations(input)
            .map(|e| quote! { const __SNAPSHOT: &[(&str, &str)] = #e; }),
        Kind::EmbedStatic => {
            crate::expand_embed_static(input).map(|e| quote! { fn __snapshot() { let _ = #e; } })
        }
        Kind::Main(args) => crate::expand_main(args.clone(), input),
        Kind::DataStep(args) => crate::data_step::expand(args.clone(), input),
    };
    let tokens = out.unwrap_or_else(|e| panic!("{}: expansion failed: {e}", fx.name));
    let file: syn::File = syn::parse2(tokens.clone())
        .unwrap_or_else(|e| panic!("{}: expansion is not a file: {e}\n{tokens}", fx.name));
    let text = prettyplease::unparse(&file);
    // Absolute paths (`include_bytes!`) differ per checkout.
    text.replace(env!("CARGO_MANIFEST_DIR"), "$CARGO_MANIFEST_DIR")
}

fn snapshot_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots")
}

fn env_on(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| v == "1")
}

fn read_counts(path: &std::path::Path) -> BTreeMap<String, usize> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| {
            let (name, n) = l.rsplit_once(' ').expect("`name lines` per row");
            (
                name.trim().to_owned(),
                n.trim().parse().expect("line count"),
            )
        })
        .collect()
}

#[test]
fn expansions_match_the_snapshots() {
    let bless = env_on("RUSTANGO_BLESS") || env_on("RUSTANGO_BLESS_COUNTS");
    let bless_counts = env_on("RUSTANGO_BLESS_COUNTS");
    let dir = snapshot_dir();
    let counts_path = dir.join("line_counts.txt");
    let mut counts = read_counts(&counts_path);
    let fixtures = fixtures();
    let mut failures = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for fx in &fixtures {
        assert!(seen.insert(fx.name), "duplicate fixture {}", fx.name);
        let name = variant_name(fx);
        let got = expand_fixture(fx);
        let path = dir.join(format!("{name}.snap"));
        let lines = got.lines().count();
        if bless {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&path, &got).unwrap();
        } else {
            match std::fs::read_to_string(&path) {
                Ok(want) if want == got => {}
                Ok(_) => failures.push(format!(
                    "{name}: expansion changed; review and rerun with RUSTANGO_BLESS=1"
                )),
                Err(_) => failures.push(format!("{name}: no snapshot; run with RUSTANGO_BLESS=1")),
            }
        }
        if bless_counts {
            counts.insert(name, lines);
            continue;
        }
        match counts.get(&name) {
            Some(&base) if lines * 100 > base * (100 + GROWTH_PERCENT) => failures.push(format!(
                "{name}: expansion grew from {base} to {lines} lines (>{GROWTH_PERCENT}%); \
                 if intended, rerun with RUSTANGO_BLESS_COUNTS=1"
            )),
            Some(_) => {}
            None => failures.push(format!(
                "{name}: no line count; rerun with RUSTANGO_BLESS_COUNTS=1"
            )),
        }
    }
    // Both serializer variants are valid stems; anything else is stale.
    let known: std::collections::BTreeSet<String> = fixtures
        .iter()
        .flat_map(|fx| [fx.name.to_owned(), format!("{}.openapi", fx.name)])
        .collect();
    if bless_counts {
        counts.retain(|k, _| known.contains(k));
        let mut out =
            String::from("# Emitted lines per fixture; the growth guard compares with these.\n");
        for (k, v) in &counts {
            let _ = writeln!(out, "{k} {v}");
        }
        std::fs::write(&counts_path, out).unwrap();
    }
    for stale in counts.keys().filter(|k| !known.contains(*k)) {
        failures.push(format!("line_counts.txt: stale entry {stale}"));
    }
    for entry in std::fs::read_dir(&dir).unwrap() {
        let file = entry.unwrap().file_name().into_string().unwrap();
        if let Some(stem) = file.strip_suffix(".snap") {
            if !known.contains(stem) {
                failures.push(format!("stale snapshot {file}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Expansion must not depend on hash order or other run-to-run state.
#[test]
fn expansions_are_deterministic() {
    for fx in &fixtures() {
        assert_eq!(expand_fixture(fx), expand_fixture(fx), "{}", fx.name);
    }
}

/// Every model attribute key the parser accepts appears in some fixture.
#[test]
fn fixtures_cover_every_model_attribute_key() {
    fn idents(ts: TokenStream2, out: &mut std::collections::BTreeSet<String>) {
        for tt in ts {
            match tt {
                proc_macro2::TokenTree::Ident(i) => {
                    out.insert(i.to_string());
                }
                proc_macro2::TokenTree::Group(g) => idents(g.stream(), out),
                _ => {}
            }
        }
    }
    let mut all = std::collections::BTreeSet::new();
    for fx in fixtures()
        .into_iter()
        .filter(|fx| matches!(fx.kind, Kind::Model))
    {
        idents(fx.input, &mut all);
    }
    // `manager` is a removed key that only errors.
    let missing: Vec<&str> = crate::model::attrs::container::CONTAINER_ATTR_KEYS
        .iter()
        .chain(crate::model::attrs::field::FIELD_ATTR_KEYS)
        .copied()
        .filter(|k| *k != "manager")
        .filter(|k| !all.contains(*k))
        .collect();
    assert!(missing.is_empty(), "no fixture uses {missing:?}");
}

/// A `cfg(feature = ..)` in derived code is checked against the app's
/// features, not rustango's; backend gates live in rustango's `macro_rules`.
#[test]
fn expansions_carry_no_feature_cfg() {
    let offenders: Vec<&str> = fixtures()
        .iter()
        .filter(|fx| expand_fixture(fx).contains("feature = \""))
        .map(|fx| fx.name)
        .collect();
    assert!(offenders.is_empty(), "feature cfg emitted by {offenders:?}");
}
