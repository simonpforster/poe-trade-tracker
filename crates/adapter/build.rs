// sqlx::migrate! can't tell cargo about new migration files.
fn main() {
    println!("cargo:rerun-if-changed=../../migrations");
}
