fn main() {
    let exit_code = core_actions::read_parameters()
        .and_then(|parameters| core_actions::integer(&parameters, "exit_code", 0, 255))
        .unwrap_or(1);
    std::process::exit(exit_code as i32);
}
