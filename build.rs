fn main() {
    println!("cargo:rerun-if-env-changed=ARES_RELEASE");
    println!("cargo:rerun-if-env-changed=ARES_COMMIT");
}
