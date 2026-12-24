use graphql_parser::schema::{Definition, Field as SdlField, Type as SdlType, TypeDefinition, TypeExtension};
use serde::{Deserialize, Deserializer};

use carrier_core::{Error, Object, Result, Value};

use super::{summary, ImportedOperation, Names};
use crate::model::{ParamSpec, ParamType};

pub(crate) const INTROSPECTION_QUERY: &str = "
query DatasourceIntrospection {
  __schema {
    queryType { name }
    mutationType { name }
    types {
      name
      kind
      fields {
        name
        description
        args {
          name
          description
          type { kind name ofType { kind name ofType { kind name ofType { kind name } } } }
        }
        type { kind name ofType { kind name ofType { kind name ofType { kind name } } } }
      }
    }
  }
}";

/// Fields selected from an object result.
const SELECTED: usize = 8;

fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> std::result::Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Kind {
    Scalar,
    Object,
    Interface,
    Union,
    Enum,
    InputObject,
    List,
    NonNull,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TypeRef {
    kind: Kind,
    name: Option<String>,
    #[serde(rename = "ofType")]
    of: Option<Box<TypeRef>>,
}

impl TypeRef {
    /// The named type below lists and non-null marks.
    fn inner(&self) -> &Self {
        match (&self.of, self.kind) {
            (Some(of), Kind::NonNull | Kind::List) => of.inner(),
            _ => self,
        }
    }

    fn is_leaf(&self) -> bool {
        matches!(self.inner().kind, Kind::Scalar | Kind::Enum)
    }

    fn render(&self) -> String {
        match (&self.of, self.kind) {
            (Some(of), Kind::NonNull) => format!("{}!", of.render()),
            (Some(of), Kind::List) => format!("[{}]", of.render()),
            _ => self.name.clone().unwrap_or_else(|| "String".into()),
        }
    }

    fn param_type(&self) -> ParamType {
        let outer = if self.kind == Kind::NonNull { self.of.as_deref().unwrap_or(self) } else { self };
        let inner = self.inner();
        match inner.name.as_deref() {
            _ if outer.kind == Kind::List => ParamType::Array,
            Some("Int" | "Float") => ParamType::Number,
            Some("Boolean") => ParamType::Boolean,
            _ if inner.kind == Kind::InputObject => ParamType::Object,
            _ => ParamType::String,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Argument {
    name: String,
    #[serde(deserialize_with = "or_default")]
    description: String,
    #[serde(rename = "type", deserialize_with = "or_default")]
    ty: TypeRef,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Field {
    name: String,
    #[serde(deserialize_with = "or_default")]
    description: String,
    #[serde(deserialize_with = "or_default")]
    args: Vec<Argument>,
    #[serde(rename = "type", deserialize_with = "or_default")]
    ty: TypeRef,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Type {
    name: String,
    kind: Kind,
    #[serde(deserialize_with = "or_default")]
    fields: Vec<Field>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Root {
    #[serde(deserialize_with = "or_default")]
    name: String,
}

/// A GraphQL schema, as far as operations need it.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Schema {
    #[serde(deserialize_with = "or_default")]
    query_type: Root,
    #[serde(deserialize_with = "or_default")]
    mutation_type: Root,
    types: Vec<Type>,
}

/// Whether a line starts a type or schema definition.
pub(super) fn looks_like_schema(text: &str) -> bool {
    text.lines().any(|line| {
        let mut words = line.split_whitespace().skip_while(|word| *word == "extend");
        match (words.next(), words.next()) {
            (Some("schema{"), _) => true,
            (Some("schema"), Some(next)) => next.starts_with('{'),
            (Some("type"), Some(name)) => name.starts_with(|c: char| c.is_alphanumeric() || c == '_'),
            _ => false,
        }
    })
}

impl Schema {
    /// The schema of an introspection result, bare or inside `data`.
    pub fn of_introspection(document: &Value) -> Option<Self> {
        let schema = document.get("__schema").or_else(|| document.get("data")?.get("__schema"))?;
        schema.get("types")?.as_array()?;
        Self::deserialize(schema).ok()
    }

    /// Read a schema file (SDL).
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = |why: String| Error::Invalid(format!("Invalid GraphQL SDL: {why}"));
        let document =
            graphql_parser::parse_schema::<String>(text).map_err(|e| invalid(e.to_string().trim().to_owned()))?;
        let mut schema = Self { query_type: Root { name: "Query".into() }, ..Self::default() };
        schema.mutation_type.name = "Mutation".into();
        let builtin = |name: &&str| Type { name: (*name).to_owned(), kind: Kind::Scalar, fields: Vec::new() };
        schema.types.extend(["String", "ID", "Int", "Float", "Boolean"].iter().map(builtin));
        for definition in &document.definitions {
            match definition {
                Definition::SchemaDefinition(roots) => {
                    schema.query_type.name = roots.query.clone().unwrap_or_default();
                    schema.mutation_type.name = roots.mutation.clone().unwrap_or_default();
                }
                Definition::TypeDefinition(definition) => {
                    let (name, kind, fields): (_, _, &[_]) = match definition {
                        TypeDefinition::Scalar(t) => (&t.name, Kind::Scalar, &[]),
                        TypeDefinition::Object(t) => (&t.name, Kind::Object, &t.fields),
                        TypeDefinition::Interface(t) => (&t.name, Kind::Interface, &t.fields),
                        TypeDefinition::Union(t) => (&t.name, Kind::Union, &[]),
                        TypeDefinition::Enum(t) => (&t.name, Kind::Enum, &[]),
                        TypeDefinition::InputObject(t) => (&t.name, Kind::InputObject, &[]),
                    };
                    schema.add(name, kind, fields);
                }
                Definition::TypeExtension(TypeExtension::Object(t)) => schema.add(&t.name, Kind::Object, &t.fields),
                Definition::TypeExtension(_) | Definition::DirectiveDefinition(_) => {}
            }
        }
        schema.link().map_err(invalid)?;
        Ok(schema)
    }

    fn add(&mut self, name: &str, kind: Kind, fields: &[SdlField<'_, String>]) {
        let fields = fields.iter().map(|field| Field {
            name: field.name.clone(),
            description: field.description.clone().unwrap_or_default(),
            args: field
                .arguments
                .iter()
                .map(|argument| Argument {
                    name: argument.name.clone(),
                    description: argument.description.clone().unwrap_or_default(),
                    ty: type_ref(&argument.value_type),
                })
                .collect(),
            ty: type_ref(&field.field_type),
        });
        match self.types.iter_mut().find(|t| t.name == name) {
            Some(known) => known.fields.extend(fields),
            None => self.types.push(Type { name: name.to_owned(), kind, fields: fields.collect() }),
        }
    }

    /// Fill in the kinds of the types fields refer to by name.
    fn link(&mut self) -> std::result::Result<(), String> {
        let kinds: std::collections::HashMap<String, Kind> =
            self.types.iter().map(|t| (t.name.clone(), t.kind)).collect();
        let fields = self.types.iter_mut().flat_map(|t| &mut t.fields);
        for ty in fields.flat_map(|f| f.args.iter_mut().map(|a| &mut a.ty).chain([&mut f.ty])) {
            let mut inner = ty;
            while let Some(of) = &mut inner.of {
                inner = of;
            }
            let name = inner.name.as_deref().unwrap_or_default();
            inner.kind = *kinds.get(name).ok_or_else(|| format!("Unknown type: '{name}'."))?;
        }
        Ok(())
    }

    /// Queries, then mutations when wanted, `limit` in all.
    pub fn operations(&self, limit: usize, mutations: bool) -> Vec<ImportedOperation> {
        let mut names = Names::default();
        let roots = [("query", &self.query_type), ("mutation", &self.mutation_type)];
        let fields = roots.into_iter().take(if mutations { 2 } else { 1 }).flat_map(|(verb, root)| {
            let root = self.types.iter().find(|t| !root.name.is_empty() && t.name == root.name);
            root.into_iter().flat_map(move |root| root.fields.iter().map(move |field| (verb, field)))
        });
        fields.take(limit).map(|(verb, field)| self.operation(verb, field, &mut names)).collect()
    }

    fn operation(&self, verb: &str, field: &Field, names: &mut Names) -> ImportedOperation {
        let join = |render: fn(&Argument) -> String| {
            let args: Vec<String> = field.args.iter().map(render).collect();
            if args.is_empty() {
                String::new()
            } else {
                format!("({})", args.join(", "))
            }
        };
        let declared = join(|a| format!("${}: {}", a.name, a.ty.render()));
        let used = join(|a| format!("{0}: ${0}", a.name));
        let variables: Object =
            field.args.iter().map(|a| (a.name.clone(), Value::String(format!("{{params.{}}}", a.name)))).collect();
        ImportedOperation {
            name: names.unique(field.name.clone()),
            method: "POST".into(),
            path: None,
            query: Some(format!("{verb} {0}{declared} {{ {0}{used}{1} }}", field.name, self.selection(field))),
            variables: Some(variables).filter(|v| !v.is_empty()),
            params: field
                .args
                .iter()
                .map(|a| ParamSpec {
                    kind: a.ty.param_type(),
                    required: a.ty.kind == Kind::NonNull,
                    description: a.description.clone(),
                    ..ParamSpec::string(a.name.clone())
                })
                .collect(),
            response_schema: None,
            mapping: None,
            summary: summary(&field.description),
        }
    }

    /// The first plain fields of an object result; an object needs a selection.
    fn selection(&self, field: &Field) -> String {
        if field.ty.is_leaf() {
            return String::new();
        }
        let target = self.types.iter().find(|t| Some(&t.name) == field.ty.inner().name.as_ref());
        // A field with a required argument cannot be selected without one.
        let plain = |f: &&Field| f.ty.is_leaf() && !f.args.iter().any(|a| a.ty.kind == Kind::NonNull);
        let fields = target.into_iter().flat_map(|t| &t.fields).filter(plain);
        let fields: Vec<&str> = fields.map(|f| f.name.as_str()).take(SELECTED).collect();
        format!(" {{ {} }}", if fields.is_empty() { "__typename".to_owned() } else { fields.join(" ") })
    }
}

fn type_ref(ty: &SdlType<'_, String>) -> TypeRef {
    let wrap = |kind, of| TypeRef { kind, name: None, of: Some(Box::new(type_ref(of))) };
    match ty {
        SdlType::NamedType(name) => TypeRef { kind: Kind::Unknown, name: Some(name.clone()), of: None },
        SdlType::ListType(of) => wrap(Kind::List, of),
        SdlType::NonNullType(of) => wrap(Kind::NonNull, of),
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    const SDL: &str = r#"
"""Root"""
type Query {
  "All projects"
  projects(first: Int = 10, ids: [ID!]!, filter: Filter): [Project!]!
  version: String
}
type Mutation { drop(id: ID!): Boolean  version: Node }
type Project { id: ID! name: String state: State owner: User cost(currency: String!): Float }
extend type Project { extra: Date }
type User { boss: User }
interface Node { boss: User }
input Filter { q: String }
enum State { OPEN CLOSED }
scalar Date
"#;

    #[test]
    fn maps_a_schema_file() {
        assert!(looks_like_schema(SDL));
        let schema = Schema::parse(SDL).unwrap();
        let found = json!(schema.operations(10, true));
        assert_eq!(
            found[0],
            json!({
                "name": "projects", "method": "POST",
                "query": "query projects($first: Int, $ids: [ID!]!, $filter: Filter) { projects(first: $first, ids: $ids, filter: $filter) { id name state extra } }",
                "variables": {"first": "{params.first}", "ids": "{params.ids}", "filter": "{params.filter}"},
                "params": json!([
                    ParamSpec { kind: ParamType::Number, required: false, ..ParamSpec::string("first".to_owned()) },
                    ParamSpec { kind: ParamType::Array, required: true, ..ParamSpec::string("ids".to_owned()) },
                    ParamSpec { kind: ParamType::Object, required: false, ..ParamSpec::string("filter".to_owned()) },
                ]),
                "response_schema": null, "mapping": null, "summary": "All projects",
            })
        );
        assert_eq!(found[1]["query"], "query version { version }");
        assert_eq!(found[2]["query"], "mutation drop($id: ID!) { drop(id: $id) }");
        assert_eq!(found[3]["name"], "version_");
        assert_eq!(found[3]["query"], "mutation version { version { __typename } }");
        assert_eq!(schema.operations(10, false).len(), 2);
        assert_eq!(schema.operations(3, true).len(), 3);
    }

    #[test]
    fn maps_an_introspection_result_the_same_way() {
        let document = json!({"data": {"__schema": {
            "queryType": {"name": "Q"}, "mutationType": null,
            "types": [
                {"name": "Q", "kind": "OBJECT", "fields": [{"name": "user", "description": null,
                    "args": [{"name": "id", "description": null, "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "SCALAR", "name": "ID", "ofType": null}}}],
                    "type": {"kind": "OBJECT", "name": "User", "ofType": null}}]},
                {"name": "User", "kind": "OBJECT", "fields": [{"name": "id", "args": [], "type": {"kind": "SCALAR", "name": "ID"}}]},
                {"name": "E", "kind": "ENUM", "fields": null},
            ],
        }}});
        let operations = Schema::of_introspection(&document).unwrap().operations(10, true);
        assert_eq!(operations[0].query.as_deref(), Some("query user($id: ID!) { user(id: $id) { id } }"));
        assert!(Schema::of_introspection(&json!({"data": null})).is_none());
    }
}
