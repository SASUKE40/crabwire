//! Console API: state and settings of the instance, platforms, prompts, audit log, files and issue reports
//! (docs/spec/21-console-api.md sections 2, 9, 10 and 12).

use crate::app::SharedApp;
use axum::Router;

mod audit;
mod files;
mod instance;
mod issue;
pub mod kit;
mod platforms;
#[cfg(test)]
pub mod testing;
mod update;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .merge(audit::routes())
        .merge(files::routes())
        .merge(instance::routes())
        .merge(issue::routes())
        .merge(platforms::routes())
        .merge(update::routes())
}

#[cfg(test)]
mod tests {
    use super::testing::{Console, error, raw};
    use crate::{app::App, config::test_config};
    use axum::{body::Body, http::Request};
    use serde_json::json;

    #[tokio::test]
    async fn everything_needs_the_signed_in_owner() {
        let app = App::for_tests(test_config(json!({})));
        let console = Console::new(&app).await;
        let reads = "health settings about platforms prompts prompts/none update audit files files/f_1/content \
                     settings/files issue-report memory memory/settings memory/export memory/backup \
                     connections/slack connections/slack/avatar companions bot-identities/slack";
        let writes = "settings/locale update settings/files issue-report/url issue-report/drafts/x/close \
                      memory/settings memory/import memory/backup memory/backup/now memory/backup/restore \
                      memory/x/edit connections/lark/credentials companions/x/revoke bot-identities/slack";
        let paths = |list: &'static str, method: &'static str| list.split_whitespace().map(move |p| (method, p));
        for (method, path) in paths(reads, "GET").chain(paths(writes, "POST")) {
            let request = Request::builder().method(method).uri(format!("/api/{path}"));
            let got = raw(&console.router, request.body(Body::empty()).unwrap()).await;
            assert_eq!(got.status, 401, "{method} {path}");
            assert!(got.headers["cache-control"].to_str().unwrap().contains("no-store"));
        }
        for (_, path) in paths(writes, "POST") {
            let mut request = console.request("POST", &format!("/{path}")).body(Body::empty()).unwrap();
            request.headers_mut().remove("x-csrf-token");
            let got = console.send(request).await;
            assert_eq!((got.status, got.body), (403, error("csrf")), "{path}");
        }
    }
}
