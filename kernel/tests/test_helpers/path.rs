use hyperreactor_kernel::contract::field::FieldPath;

pub fn path(text: &str) -> FieldPath {
    FieldPath::parse(text).expect("path parses")
}
