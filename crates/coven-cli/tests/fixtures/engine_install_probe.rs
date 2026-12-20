use std::io::Write;

fn main() {
    assert_eq!(std::env::args_os().nth(1).unwrap(), "--version");
    let binary = std::env::current_exe().unwrap();
    let old = binary.parent().unwrap().ends_with("0.9.3");
    println!("coven-code {}", if old { "0.9.3" } else { "1.2.3" });
    std::io::stdout().flush().unwrap();
    if binary.with_extension("stall").exists() {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
}
