use tests_build::tokio;

#[tokio::main]
async fn never() -> ! {
    loop {}
}

#[tokio::main]
async fn impl_trait() -> impl Iterator<Item = impl core::fmt::Debug> {
    [()].into_iter()
}

#[tokio::main]
async fn impl_trait2() -> Result<(), impl core::fmt::Debug> {
    Err(())
}

#[tokio::main]
async fn impl_trait_with_explicit_return() -> Result<(), impl core::fmt::Debug> {
    return Err(());
}

#[tokio::main]
async fn never_with_semicolon() -> ! {
    panic!();
}

fn main() {
    if impl_trait().count() == 10 {
        never();
    }
    let _ = impl_trait2();
    let _ = impl_trait_with_explicit_return();
    let _ = never_with_semicolon;
}
