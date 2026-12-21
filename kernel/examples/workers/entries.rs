// Trusted example. One persistent instance accepts two whitelisted entry names.
use std::io::{self,BufRead,Write};
use std::sync::atomic::{AtomicI32,Ordering};
struct Model{bias:AtomicI32}
impl Model{
    fn predict(&self,x:i32)->i32{x.saturating_add(self.bias.load(Ordering::Acquire))}
    fn reset(&self,bias:i32)->i32{self.bias.swap(bias,Ordering::AcqRel)}
}
fn main(){
    let p=Model{bias:AtomicI32::new(0)};
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Some((name,arg))=line.split_once(' ') else{break};
        let Ok(n)=arg.parse::<i32>() else{break};
        let result=match name{"predict"=>p.predict(n),"reset"=>p.reset(n),_=>break};
        writeln!(out,"{result}").unwrap();
        out.flush().unwrap();
    }
}
