use std::future::Future;

use super::{failed, part_span, watched};

/// Run `work` in a span called `name`: a command, a scheduled task, or work a
/// handler spawns. Outside a request it starts a trace of its own.
///
/// An `Err` marks the span with the error's type, never its text. The span
/// takes its parent from where `task` is called, so write
/// `tokio::spawn(task("resize", work))`, not `task` inside the spawned block.
///
/// ```
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), std::num::ParseIntError> {
/// let sum = rustango_telemetry::task("add_up", async { "7".parse::<i32>() }).await?;
/// assert_eq!(sum, 7);
/// # Ok(())
/// # }
/// ```
pub fn task<W>(name: &'static str, work: W) -> impl Future<Output = W::Output>
where
    W: Future,
    W::Output: Outcome,
{
    let span = part_span!("task", "internal", name);
    watched(span, work, |span, out| {
        if let Some(error) = out.error_type() {
            failed(span, error);
        }
    })
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for () {}
    impl<T, E> Sealed for Result<T, E> {}
}

/// What a [`task`] may give back: nothing, or a `Result`.
pub trait Outcome: sealed::Sealed {
    /// The name of the error's type, when it failed.
    #[doc(hidden)]
    fn error_type(&self) -> Option<&'static str>;
}

impl Outcome for () {
    fn error_type(&self) -> Option<&'static str> {
        None
    }
}

impl<T, E> Outcome for Result<T, E> {
    fn error_type(&self) -> Option<&'static str> {
        self.is_err().then(std::any::type_name::<E>)
    }
}
