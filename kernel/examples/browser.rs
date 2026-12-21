fn main() {
    if std::env::args().nth(1).as_deref() == Some("--media") {
        hyperreactor_kernel::browser::media::serve()
    } else {
        hyperreactor_kernel::browser::serve()
    }
}
