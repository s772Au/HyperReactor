//! The management contract stays a single versioned document. A patch
//! addresses top-level components by name. Optional objects and arrays are
//! wholly inside one component, so positional edits only need its old value.
use super::TriggerConfig;
use serde_json::{Map, Value};

fn json<T: serde::Serialize>(part: &T) -> Value {
    serde_json::to_value(part).expect("trigger config is plain data")
}

// Keep projection, reconstruction and diff on the same exhaustive list.
// A new top-level field fails the destructuring below until included.
macro_rules! components {
    ($($part:ident),+ $(,)?) => {
        impl TriggerConfig {
            pub(super) fn project(&self, include: impl Fn(&str)->bool) -> Value {
                let Self { $($part),+ } = self;
                let mut object = Map::new();
                $(if include(stringify!($part)) {
                    object.insert(stringify!($part).into(),json($part));
                })+
                Value::Object(object)
            }

            pub(super) fn patch_base(&self, patch:&Value)->Value {
                self.project(|name|patch.get(name).is_some())
            }

            /// Decode only touched components with the public decoder. Keep
            /// every untouched typed value, including non-default values.
            pub(super) fn with_components(&self, updated:&Value)->Result<Self, serde_json::Error>{
                let mut next = Self::from_value(updated)?;
                $(if updated.get(stringify!($part)).is_none() {
                    next.$part = self.$part.clone();
                })+
                Ok(next)
            }

            pub(crate) fn changed_components(&self, next:&Self)->(Value,Value) {
                let mut old=Map::new();
                let mut new=Map::new();
                $(if self.$part!=next.$part {
                    old.insert(stringify!($part).into(),json(&self.$part));
                    new.insert(stringify!($part).into(),json(&next.$part));
                })+
                (Value::Object(old),Value::Object(new))
            }
        }
    };
}
components!(
    identity, source, schedule, limits, target, inference, context, input, capture, view, output,
    validity, lifecycle
);
