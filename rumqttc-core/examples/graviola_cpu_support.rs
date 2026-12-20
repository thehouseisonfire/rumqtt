// Used by the local test hook to check the provider's runtime requirements.
fn main() {
    if graviola::util::is_cpu_supported() {
        println!("supported");
    } else {
        println!("unsupported");
    }
}
