//! REST APIs: viewsets, serializers, OpenAPI, JSON:API, versioning and
//! pagination.

/// Serializer layer — `#[derive(Serializer)]` + [`serializer::ModelSerializer`].
/// Typed JSON output from model instances with field control and validation.
#[cfg(feature = "serializer")]
pub mod serializer;

/// OpenAPI 3.1 spec builder + Swagger UI / Redoc viewer routes.
/// Hand-build a spec with [`openapi::OpenApiSpec`] and mount it under
/// [`openapi::router::openapi_router`] (requires the `admin` feature).
#[cfg(feature = "openapi")]
pub mod openapi;

/// JSON:API v1.1 response envelope — wrap a flat `serde_json::Value`
/// (typical [`serializer`] output) in the `{"data": {"type", "id",
/// "attributes": {...}}}` shape clients expect. See
/// [`jsonapi::to_resource`] + [`jsonapi::to_collection`].
pub mod jsonapi;

/// API versioning — extract version from header / query / URL prefix.
/// See [`api_version::VersionStrategy`] and [`api_version::ApiVersion`].
#[cfg(feature = "admin")]
pub mod api_version;

/// Pagination helpers — RFC 5988 Link headers + cursor params.
/// See [`pagination::LinkHeaderBuilder`].
pub mod pagination;

/// ModelViewSet — five REST endpoints for any [`Model`](crate::Model) table in
/// about five lines. Runs on all three backends, including the
/// `.serializer()` render extension. See [`viewset::ViewSet`].
///
/// `router(prefix, &PgPool)` keeps a PG-typed pool argument for source
/// compatibility. `tenant_router(prefix)` works on every dialect and needs
/// the `tenancy` feature; the static-pool CRUD ViewSet needs only `admin`.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub mod viewset;
