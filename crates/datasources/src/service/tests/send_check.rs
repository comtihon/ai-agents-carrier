//! Request handlers need futures that can move between threads. Nothing here
//! runs: it compiles or it does not.

use super::*;
use crate::model::SourceKind;

fn is_send<T: Send>(_: T) {}

#[allow(dead_code)]
struct Bodies {
    create: CreateSource,
    update: UpdateSource,
    trial: TrialRequest,
    compile: CompileRequest,
    preview: PreviewInput,
    probe: SheetProbeRequest,
}

#[allow(dead_code)]
fn service(service: &DataSourceService, c: &Caller, bodies: Bodies) {
    let (raw, params) = (&Value::Null, &Object::new());
    is_send(service.list(c, None));
    is_send(service.summaries(c, None));
    is_send(service.get(c, "", None));
    is_send(service.create(c, bodies.create));
    is_send(service.update(c, "", bodies.update));
    is_send(service.delete(c, ""));
    is_send(service.resolve(c, ""));
    is_send(service.extend(c, "", Vec::new()));
    is_send(service.try_operation(c, bodies.trial));
    is_send(service.bindings(c, ""));
    is_send(service.create_binding(c, "", raw));
    is_send(service.update_binding(c, "", "", raw));
    is_send(service.put_binding(c, "", raw));
    is_send(service.delete_binding(c, "", ""));
    is_send(service.preview_binding(c, "", "", bodies.preview));
    is_send(service.compile(c, "", "", bodies.compile));
    is_send(service.code(c, "", ""));
    is_send(service.edit_code(c, "", "", "", params));
    is_send(service.activate(c, "", ""));
    is_send(service.retest(c, "", ""));
    is_send(service.mark_stale(c, "", "", ""));
    is_send(service.probe("", SourceKind::Http, None));
    is_send(service.fetch_schema("", SourceKind::Http, None));
    is_send(service.resolve_google_file(""));
    is_send(service.probe_sheet(c, &bodies.probe));
}
