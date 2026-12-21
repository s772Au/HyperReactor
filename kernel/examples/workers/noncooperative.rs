// Test fixture: accepts one start message and deliberately never reads cancellation.
use std::io::{self, Write};
fn main(){
    println!("ready");
    io::stdout().flush().unwrap();
    let mut line=String::new();
    io::stdin().read_line(&mut line).unwrap();
    if line.trim()!="start"{return;}
    println!("running");
    io::stdout().flush().unwrap();
    loop {std::thread::park();}
}
