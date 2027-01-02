use jsonschema::Validator;
use referencing::{Registry, Resolver, SPECIFICATIONS};
use serde_json::Value;

/// A schema with everything that it refers to, ready for use.
pub struct Schema {
    registry: Held,
    address: String,
    pub(crate) validator: Validator,
}

pub(crate) enum Held {
    /// The drafts of JSON Schema.
    BuiltIn,
    Own(Registry<'static>),
}

/// A part of a schema, and from where the references in it count.
#[derive(Clone)]
pub(crate) struct Part<'a> {
    pub value: &'a Value,
    pub resolver: Resolver<'a>,
}

impl Schema {
    pub(crate) fn new(registry: Held, address: &str) -> Result<Self, String> {
        let validator = jsonschema::options()
            .with_registry(registry.get())
            .build_at(address, "")
            .map_err(|error| format!("the schema {address} cannot be used: {}", error.masked()))?;
        Ok(Self { registry, address: address.to_owned(), validator })
    }

    pub(crate) fn root(&self) -> Option<Part<'_>> {
        let address = referencing::uri::from_str(&self.address).ok()?;
        let (value, resolver, _) = self.registry.get().resolver(address).lookup("#").ok()?.into_inner();
        Some(Part { value, resolver })
    }
}

impl Held {
    fn get(&self) -> &Registry<'static> {
        match self {
            Self::BuiltIn => &SPECIFICATIONS,
            Self::Own(registry) => registry,
        }
    }
}
