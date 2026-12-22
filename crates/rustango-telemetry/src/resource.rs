//! Who sends: the service, this process, and the place it runs in.

use std::path::Path;

use opentelemetry::{KeyValue, Value};
use opentelemetry_resource_detectors::{
    ContainerResourceDetector, HostResourceDetector, K8sResourceDetector, OsResourceDetector,
    ProcessResourceDetector, ServiceInstanceIdResourceDetector,
};
use opentelemetry_sdk::resource::{
    EnvResourceDetector, ResourceDetector, SdkProvidedResourceDetector, TelemetryResourceDetector,
};
use opentelemetry_sdk::Resource;

const INSTANCE: &str = "service.instance.id";

/// Where the process runs, as far as it can tell without asking anybody.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Server,
    Container,
    Kubernetes,
}

impl Place {
    fn current() -> Self {
        if std::env::var_os("KUBERNETES_SERVICE_HOST").is_some() {
            return Self::Kubernetes;
        }
        let marked = ["/.dockerenv", "/run/.containerenv"]
            .iter()
            .any(|file| Path::new(file).exists());
        if marked || !ContainerResourceDetector.detect().is_empty() {
            return Self::Container;
        }
        Self::Server
    }

    /// The detectors find more than may leave: the command line with its
    /// passwords, the machine's secret id, a container's name as a host's.
    fn sends(self, key: &str) -> bool {
        match key {
            INSTANCE | "os.type" | "container.id" => true,
            "process.pid" => self == Self::Server,
            // A laptop's name often holds a person's name.
            "host.name" | "host.arch" => self == Self::Server && cfg!(target_os = "linux"),
            // Not `k8s.pod.name`: that detector guesses it from the host name.
            "k8s.namespace.name" => self == Self::Kubernetes,
            _ => false,
        }
    }
}

/// What the official detectors find, less what must stay home.
struct Detected(Place);

impl ResourceDetector for Detected {
    fn detect(&self) -> Resource {
        let mut detectors: Vec<Box<dyn ResourceDetector>> = vec![
            Box::new(ServiceInstanceIdResourceDetector),
            Box::new(OsResourceDetector),
            Box::new(ProcessResourceDetector),
            Box::new(ContainerResourceDetector),
            Box::new(K8sResourceDetector),
        ];
        // On a Mac it starts a program.
        if self.0.sends("host.name") {
            detectors.push(Box::new(HostResourceDetector::default()));
        }
        keep(&detectors, |key, _| self.0.sends(key))
    }
}

/// `OTEL_RESOURCE_ATTRIBUTES`. An empty value is one that was not filled in: it
/// must not take the place of a detected one.
struct FromEnv;

impl ResourceDetector for FromEnv {
    fn detect(&self) -> Resource {
        keep(&[Box::new(EnvResourceDetector::new())], |_, value| {
            !value.as_str().is_empty()
        })
    }
}

fn keep(
    detectors: &[Box<dyn ResourceDetector>],
    wanted: impl Fn(&str, &Value) -> bool,
) -> Resource {
    let found = Resource::builder_empty().with_detectors(detectors).build();
    let kept = found
        .iter()
        .filter(|(key, value)| wanted(key.as_str(), value))
        .map(|(key, value)| KeyValue::new(key.clone(), value.clone()));
    Resource::builder_empty().with_attributes(kept).build()
}

/// The later one wins: detected, `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_SERVICE_NAME`,
/// then `own`. The warning is for after the logs work.
pub(crate) fn resource(own: Vec<KeyValue>) -> (Resource, Option<String>) {
    let place = Place::current();
    let resource = Resource::builder_empty()
        .with_detectors(&[
            Box::new(Detected(place)),
            Box::new(TelemetryResourceDetector),
            Box::new(FromEnv),
            // `OTEL_SERVICE_NAME`, else what the line above says.
            Box::new(SdkProvidedResourceDetector),
        ])
        .with_attributes(own)
        .build();
    let id = text(&resource, INSTANCE);
    let mut names = vec![
        text(&resource, "k8s.pod.name"),
        text(&resource, "k8s.pod.uid"),
    ];
    names.push(std::env::var("HOSTNAME").unwrap_or_default());
    let warning = (place == Place::Kubernetes && looks_shared(&id, &names)).then(|| {
        format!(
            "{INSTANCE} is `{id}`, which does not name this pod: when every pod has the same id, \
             their metrics overwrite each other. Leave it out, or put the pod's name in it"
        )
    });
    (resource, warning)
}

pub(crate) fn text(resource: &Resource, key: &'static str) -> String {
    resource
        .get(&key.into())
        .map_or_else(String::new, |value| value.to_string())
}

/// `true` for an id that is neither random nor made from one of the pod's `names`.
fn looks_shared(id: &str, names: &[String]) -> bool {
    let random = id.bytes().filter(|b| *b != b'-').count() == 32
        && id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit());
    !random
        && !names
            .iter()
            .any(|name| !name.is_empty() && id.contains(name.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_place_sends_only_what_is_true_there() {
        const ALL: [Place; 3] = [Place::Server, Place::Container, Place::Kubernetes];
        let sent = |key| ALL.map(|place| place.sends(key));
        let linux = cfg!(target_os = "linux");
        assert_eq!(sent(INSTANCE), [true, true, true]);
        assert_eq!(sent("host.name"), [linux, false, false]);
        assert_eq!(sent("process.pid"), [true, false, false]);
        assert_eq!(sent("k8s.namespace.name"), [false, false, true]);
        for private in ["process.command_args", "host.id", "k8s.pod.name"] {
            assert_eq!(sent(private), [false, false, false], "{private}");
        }
    }

    /// The detector crate may learn to send more; this shows it stays home.
    #[test]
    fn a_detector_cannot_add_a_key() {
        for place in [Place::Server, Place::Container, Place::Kubernetes] {
            let found = Detected(place).detect();
            assert!(found.get(&INSTANCE.into()).is_some());
            for (key, _) in found.iter() {
                assert!(place.sends(key.as_str()), "{place:?} sent {key}");
            }
        }
    }

    #[test]
    fn an_id_that_does_not_name_the_pod_looks_shared() {
        let pod = ["web-7f9c-x2".to_owned(), String::new()];
        for own in [
            "shop.web-7f9c-x2.web",
            "01a29fba-6af3-756a-8b8f-87cb46f205e4",
            "9e1758ce00f047b79d844433522bc31f",
        ] {
            assert!(!looks_shared(own, &pod), "{own}");
        }
        // The last one is what Kubernetes leaves of a name it does not know yet.
        for shared in ["web", "shop-production", "$(POD_NAME).web"] {
            assert!(looks_shared(shared, &pod), "{shared}");
        }
    }
}
