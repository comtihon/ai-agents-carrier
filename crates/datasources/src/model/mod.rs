//! What a data source is, exactly as stored and sent.

mod auth;
mod binding;
mod binding_parts;
mod definition;
mod operation;
mod validate;
mod validate_binding;

pub use auth::{DataSourceAuth, SecretRefs, SecretSlot};
pub use binding::{BindingKind, BindingOutput, BindingTier, SheetBinding};
pub use binding_parts::{
    Author, BindingResolution, BlankPolicy, CellRange, CellWrite, Clause, ComputeSpec, DateRender, FilterClause, FilterGroup,
    FilterOp, GoldenFixture, InputOption, Junction, OnMissingRead, OnMissingWrite, OutputShape, ReadMode, ReadSpec,
    SheetDocument, SheetProvider, SheetSchema, TaggedValue, ValueRender, WriteMode, WriteSpec, COMPUTE_PATH_PREFIX,
};
pub use definition::{
    BigQuerySpec, DataSourceDefinition, PubSubSpec, SourceKind, DEFAULT_MAX_RESULT_BYTES,
};
pub use operation::{
    CachePolicy, OperationDefinition, PageLocation, Paginate, PaginateType, ParamSpec, ParamType, RetryPolicy,
};
pub use validate::validate_operations;
pub use validate_binding::{validate_binding, validate_bindings, SIGNATURE_VERSION};
