use std::time::Duration;

fn main() {
    let Ok(seconds) = core_actions::read_parameters()
        .and_then(|parameters| core_actions::integer(&parameters, "seconds", 1, 3600))
    else {
        std::process::exit(1);
    };
    std::thread::sleep(Duration::from_secs(seconds));
}
