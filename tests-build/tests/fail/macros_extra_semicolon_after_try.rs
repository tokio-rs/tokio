use tests_build::tokio;

#[tokio::main]
async fn extra_semicolon() -> Result<(), ()> {
    Ok(())?;
    Ok(());
}

fn main() {}
