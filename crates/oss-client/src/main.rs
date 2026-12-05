//! Open SubSpace game client.
//!
//! Everything is in the library beside this file; a build outside this repository
//! starts the same client the same way, with mechanisms and a client profile of
//! its own (see the `oss_client` crate documentation).

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The version alone, before anything else is read or started.
    if oss_client::asks_for_version(&args) {
        println!("{}", oss_client::version_line());
        return;
    }
    oss_client::init_logging();
    let usage = || oss_client::usage(&oss_client::Supplied::default().mechanisms);
    match oss_client::options(args.into_iter()) {
        Ok(None) => println!("{}\n\n{}", oss_client::version_line(), usage()),
        Ok(Some(opts)) => {
            if let Err(e) = oss_client::run(opts) {
                // The log's last lines first, then what ended it.
                oss_client::flush_logging();
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
        Err(e) => {
            oss_client::flush_logging();
            eprintln!("error: {e}\n\n{}", usage());
            std::process::exit(2);
        }
    }
    oss_client::flush_logging();
}
