use hello_extension::HelloPlugin;

fn main() {
    if extension_sdk::run(HelloPlugin).is_err() {
        eprintln!("hello extension failed");
        std::process::exit(1);
    }
}
