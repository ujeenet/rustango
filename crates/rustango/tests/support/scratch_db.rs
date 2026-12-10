//! A database of one test's own, dropped when the guard goes out of
//! scope, also when the test panics (#2222).

use rustango::sql::Pool;

/// A per-test database on a PG or MySQL server; `Drop` removes it.
pub struct ScratchDb {
    name: String,
    admin_url: String,
    url: String,
}

#[allow(dead_code)]
impl ScratchDb {
    /// Creates `<prefix>_<pid>_<nanos>` on the server behind `admin_url`.
    pub async fn create(admin_url: &str, prefix: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self::named(
            admin_url,
            &format!("{prefix}_{}_{nanos}", std::process::id()),
        )
        .await
    }

    /// Creates `name` exactly, dropping a copy an earlier run left.
    pub async fn named(admin_url: &str, name: &str) -> Self {
        let name = name.to_owned();
        let admin = Pool::connect(admin_url).await.expect("connect admin");
        let quoted = admin.dialect().quote_ident(&name);
        for sql in [
            format!("DROP DATABASE IF EXISTS {quoted}"),
            format!("CREATE DATABASE {quoted}"),
        ] {
            rustango::sql::raw_execute_pool(&sql, Vec::new(), &admin)
                .await
                .expect("create database");
        }
        admin.close().await;
        let (base, _) = admin_url.rsplit_once('/').expect("URL names a database");
        Self {
            url: format!("{base}/{name}"),
            name,
            admin_url: admin_url.to_owned(),
        }
    }

    /// Guards `name`, which the test has the code under test create: drops
    /// a copy an earlier run left, but creates nothing.
    pub async fn adopt(admin_url: &str, name: &str) -> Self {
        let made = Self::named(admin_url, name).await;
        let admin = Pool::connect(admin_url).await.expect("connect admin");
        let sql = format!("DROP DATABASE {}", admin.dialect().quote_ident(name));
        rustango::sql::raw_execute_pool(&sql, Vec::new(), &admin)
            .await
            .expect("drop database");
        admin.close().await;
        made
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for ScratchDb {
    fn drop(&mut self) {
        let (admin_url, name, url) = (self.admin_url.clone(), self.name.clone(), self.url.clone());
        // Own thread and runtime: this may run inside a test's runtime or its unwind.
        let dropped = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                #[cfg(feature = "postgres")]
                let roles = rustango::testkit::matrix::tenant_roles_in(&url).await;
                #[cfg(not(feature = "postgres"))]
                let roles: Vec<String> = {
                    let _ = &url;
                    Vec::new()
                };
                let admin = Pool::connect(&admin_url).await.map_err(|e| e.to_string())?;
                let dialect = admin.dialect();
                let force = if dialect.kind() == rustango::sql::DialectKind::Postgres {
                    " WITH (FORCE)"
                } else {
                    ""
                };
                let sql = format!(
                    "DROP DATABASE IF EXISTS {}{force}",
                    dialect.quote_ident(&name)
                );
                let res = rustango::sql::raw_execute_pool(&sql, Vec::new(), &admin).await;
                // Roles are server-wide; once the database is gone nothing holds them.
                for role in roles {
                    let sql = format!("DROP ROLE IF EXISTS {}", dialect.quote_ident(&role));
                    let _ = rustango::sql::raw_execute_pool(&sql, Vec::new(), &admin).await;
                }
                admin.close().await;
                res.map(drop).map_err(|e| e.to_string())
            })
        })
        .join();
        if let Err(e) = dropped.unwrap_or_else(|_| Err("drop thread panicked".to_owned())) {
            eprintln!("could not drop scratch database {}: {e}", self.name);
        }
    }
}
