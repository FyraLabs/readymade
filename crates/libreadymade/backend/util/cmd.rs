#[macro_export]
macro_rules! cmd {
    ($process:literal $([$($args:expr),+$(,)?])? => |$cmd:tt| $err:expr) => {
        let status = $crate::prelude::WrapErr::wrap_err(
            ::std::process::Command::new($process)
                $(
                    $(.args($args))+
                )?
                .status(),
            concat!("fail to execute ", $process),
        )?;
        if !status.success() {
            #[allow(clippy::let_underscore_untyped)]
            let $cmd = status;
            $err;
        }
    };
}
