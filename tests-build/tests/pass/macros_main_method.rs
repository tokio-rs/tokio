use tests_build::tokio;

struct Value;

impl Value {
    #[tokio::main]
    async fn new() -> Self {
        return Self;
    }

    #[tokio::main]
    async fn into_result(self) -> Result<Self, ()> {
        Ok(())?;
        return Ok(self);
    }
}

#[deny(unreachable_code)]
#[tokio::main]
async fn diverging_body() -> Result<(), ()> {
    panic!();
}

fn main() {
    let _ = Value::new().into_result().unwrap();
    let _ = diverging_body;
}
