use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(n)=line.parse::<u32>() else {break;};
        writeln!(out,"{}",if n>=128 {"hit"}else{"idle"}).unwrap();
        out.flush().unwrap();
    }
}
