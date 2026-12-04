// The error tracker the error reports are tried against: a real GlitchTip (scripts/dev.sh starts
// it and writes GLITCHTIP_URL and the account's GLITCHTIP_TOKEN into .env; CI's service is
// provisioned by scripts/ci.sh). Each test makes a project of its own, with its own DSN, so the
// tests can't see each other's reports. `include!`d by the tests that need it, with no `use` of
// its own: it needs `serde_json::{Value, json}` in scope.

struct Glitchtip {
    url: String,
    token: String,
}

/// A project of the tracker made for one test.
struct TrackerProject {
    /// Its DSN: `http://<key>@<host>/<id>`, what the app is told to report to.
    dsn: String,
    /// Its slug, in the API's paths.
    slug: String,
}

impl Glitchtip {
    /// The tracker, or none where there is none to be had (GitHub's macOS and Windows runners
    /// have no Docker): the test says so and ends. `THECA_TEST_GLITCHTIP=1` (Woodpecker, where
    /// it is always there) makes that a failure.
    fn from_env() -> Option<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        dotenvy::from_path(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".env")).ok();
        let (url, token) = (
            std::env::var("GLITCHTIP_URL"),
            std::env::var("GLITCHTIP_TOKEN"),
        );
        match (url, token) {
            (Ok(url), Ok(token)) => Some(Self {
                url: url.trim_end_matches('/').to_owned(),
                token,
            }),
            _ => {
                assert!(
                    std::env::var("THECA_TEST_GLITCHTIP").is_err(),
                    "THECA_TEST_GLITCHTIP is set, and there is no GlitchTip: GLITCHTIP_URL and GLITCHTIP_TOKEN"
                );
                eprintln!("skipped: no GlitchTip (GLITCHTIP_URL, GLITCHTIP_TOKEN: scripts/dev.sh)");
                None
            }
        }
    }

    /// The API, as the test account: the answer's JSON (an error answer is a failed test).
    async fn api(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Value {
        // A client of its own for each call: the tests each have a runtime, and a pooled
        // connection dies with the runtime that opened it ("runtime dropped the dispatch task")
        let mut request = reqwest::Client::new()
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(
            status.is_success(),
            "GlitchTip {path} answered {status}: {text}"
        );
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    /// A new project (its name a random id) in the organization `theca`.
    async fn project(&self) -> TrackerProject {
        let name = uuid::Uuid::now_v7().to_string();
        let project = self
            .api(
                reqwest::Method::POST,
                "/api/0/teams/theca/theca/projects/",
                Some(json!({ "name": name, "platform": "rust" })),
            )
            .await;
        let slug = project["slug"]
            .as_str()
            .expect("the project's slug")
            .to_owned();
        let keys = self
            .api(
                reqwest::Method::GET,
                &format!("/api/0/projects/theca/{slug}/keys/"),
                None,
            )
            .await;
        let dsn = keys[0]["dsn"]["public"]
            .as_str()
            .expect("the project's DSN")
            .to_owned();
        TrackerProject { dsn, slug }
    }

    /// The events the project holds now, newest first.
    async fn events(&self, project: &TrackerProject) -> Vec<Value> {
        let events = self
            .api(
                reqwest::Method::GET,
                &format!("/api/0/projects/theca/{}/events/", project.slug),
                None,
            )
            .await;
        events.as_array().cloned().unwrap_or_default()
    }

    /// The events once there are `count` of them: GlitchTip's worker takes a moment (about a
    /// second, tried), so it asks again for up to `seconds`. Fewer at the end is the answer,
    /// not an error: a test that expects nothing waits the whole time.
    async fn wait_for_events(
        &self,
        project: &TrackerProject,
        count: usize,
        seconds: u64,
    ) -> Vec<Value> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        loop {
            let events = self.events(project).await;
            if events.len() >= count || std::time::Instant::now() >= deadline {
                return events;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
}
