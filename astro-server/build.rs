// `sqlx::migrate!` embeds the migrations at compile time, but cargo only knows
// to rebuild when Rust sources change. Without this, editing only the SQL
// leaves the old schema baked into the binary.
fn main() {
    println!("cargo:rerun-if-changed=../migrations");
}
