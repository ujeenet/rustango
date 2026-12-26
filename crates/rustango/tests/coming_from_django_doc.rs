//! Backing test for `docs/coming-from-django.md`: the page is published and
//! every Rustango API name and command it cites is defined in the crate source.
//! `docs_compile_django.rs` compiles its examples. No DB.
//!
//! Run: `cargo test -p rustango --test coming_from_django_doc`

#[path = "support/coming_from.rs"]
mod coming_from;

use coming_from::FrameworkMap;

/// Every Rustango API name the page cites, with the keyword that defines it.
const CITED: &[(&str, &str)] = &[
    ("get_object_or_404", "fn"),
    ("find_or_fail", "fn"),
    ("select_related", "fn"),
    ("fetch_with_prefetch_related", "fn"),
    ("exclude", "fn"),
    ("values_dict", "fn"),
    ("values_list_flat", "fn"),
    ("annotate_count", "fn"),
    ("set_expr", "fn"),
    ("bulk_insert", "fn"),
    ("get_or_create", "fn"),
    ("update_or_create", "fn"),
    ("atomic", "fn"),
    ("on_commit", "fn"),
    ("with_static", "fn"),
    ("with_csrf", "fn"),
    ("command", "fn"),
    ("user_model", "fn"),
    ("register_action", "fn"),
    ("with_session_auth", "fn"),
    ("html_tera_from_glob", "fn"),
    ("allow_anonymous", "fn"),
    ("login_required", "fn"),
    ("login_required_or_401", "fn"),
    ("permission_required", "fn"),
    ("user_passes_test", "fn"),
    ("permissions_for_model", "fn"),
    ("filter_fields", "fn"),
    ("search_fields", "fn"),
    ("ordering_fields", "fn"),
    ("detail_action", "fn"),
    ("list_action", "fn"),
    ("cursor_pagination", "fn"),
    ("throttle_all", "fn"),
    ("read_only", "fn"),
    ("tenant_router", "fn"),
    ("connect_post_save", "fn"),
    ("send_post_save", "fn"),
    ("redirect_with_success", "fn"),
    ("parse_formset", "fn"),
    ("dispatch", "fn"),
    ("enqueue", "fn"),
    ("with_rollback", "fn"),
    ("with_truncate_after", "fn"),
    ("with_overridden", "fn"),
    ("reverse", "fn"),
    ("register_url", "macro_rules!"),
    ("register_admin_computed", "macro_rules!"),
    ("register_admin_list_filter", "macro_rules!"),
    ("register_admin_inline", "macro_rules!"),
    ("register_template_filter", "macro_rules!"),
    ("OwnedBy", "struct"),
    ("ModelForm", "struct"),
    ("CurrentSession", "struct"),
    ("TenantScope", "struct"),
    ("InMemoryMailer", "struct"),
    ("LiveServer", "struct"),
    ("Fixture", "struct"),
    ("Factory", "trait"),
    ("Job", "trait"),
    ("Scheduler", "struct"),
    ("TemplateView", "struct"),
    ("RedirectView", "struct"),
    ("FormView", "struct"),
];

/// Verbs the page names, each a string literal in the CLI sources.
const VERBS: &[&str] = &[
    "runserver",
    "startapp",
    "dbmigrate",
    "create-admin",
    "create-superuser",
    "change-password",
    "reset-password",
    "check",
    "dumpdata",
    "loaddata",
    "flush",
    "dbshell",
    "inspectdb",
    "clearsessions",
    "createcachetable",
    "sendtestemail",
    "run-workers",
    "create-tenant",
    "make:viewset",
    "make:serializer",
    "make:form",
    "make:job",
];

const MAP: FrameworkMap = FrameworkMap {
    crate_dir: env!("CARGO_MANIFEST_DIR"),
    page: "coming-from-django.md",
    locales: &[""],
    cited: CITED,
    verbs: VERBS,
};

#[test]
fn page_is_published() {
    MAP.assert_published();
}

#[test]
fn every_locale_cites_the_same_api_names() {
    MAP.assert_every_locale_cites_the_names();
}

#[test]
fn every_cited_api_name_exists_in_the_source() {
    MAP.assert_every_name_exists();
}
