//! Cost of the JSON filter adapter: the same filter through
//! `adapt_filter` and as a native Tera 2 filter, one call per loop step.
//!
//! `cargo bench -p rustango --no-default-features --features sqlite,template_views --bench template_adapter`

use std::collections::HashMap;

use criterion::{criterion_group, criterion_main, Criterion};
use rustango::templates::extensions::{adapt_filter, Result};
use rustango::templates::tera;
use serde_json::Value;

const CALLS: usize = 1000;

fn capfirst(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

fn capfirst_json(v: &Value, _: &HashMap<String, Value>) -> Result<Value> {
    Ok(capfirst(v.as_str().unwrap_or_default()).into())
}

fn adapter(c: &mut Criterion) {
    let mut t = tera::Tera::default();
    t.register_filter("cap_json", adapt_filter(capfirst_json));
    t.register_filter("cap_native", |s: &str, _: tera::Kwargs, _: &tera::State| {
        capfirst(s)
    });
    for f in ["cap_json", "cap_native"] {
        let src = format!(
            r#"{{% for i in range(end={CALLS}) %}}{{{{ "hello world" | {f} }}}}{{% endfor %}}"#
        );
        t.add_raw_template(f, &src).unwrap();
    }
    let ctx = tera::Context::new();
    for f in ["cap_json", "cap_native"] {
        c.bench_function(&format!("{f} x{CALLS}"), |b| {
            b.iter(|| t.render(f, &ctx).unwrap())
        });
    }
}

criterion_group!(benches, adapter);
criterion_main!(benches);
