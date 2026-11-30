//! Admin::McpClientsController#create and #update, from
//! spec/requests/admin/mcp_clients_controller_spec.rb.

use crate::common;

use common::chat_client::Client;
use common::{TestDb, config, state};
use discourse_rs::config::RailsEnv;

const CALLBACK: &str = "https://client.example.com/callback";
const CORRECTED: &str = "https://client.example.com/corrected-callback";

async fn client_row(db: &TestDb, registration_type: &str, trust_state: &str) {
    sqlx::query(
        "INSERT INTO mcp_oauth_clients (id, client_id, name, registration_type, trust_state, \
         redirect_uris, created_at, updated_at) \
         VALUES (501, 'example-client', 'Example client', $1, $2, $3, now(), now())",
    )
    .bind(registration_type)
    .bind(trust_state)
    .bind(vec![CALLBACK.to_string()])
    .execute(&db.pool)
    .await
    .unwrap();
}

type Row = (String, String, Vec<String>, String, String, bool);

async fn row(db: &TestDb) -> Row {
    sqlx::query_as(
        "SELECT client_id, name, redirect_uris, trust_state, registration_type, admin_managed \
         FROM mcp_oauth_clients WHERE id = 501",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[tokio::test]
async fn update_corrects_a_registration_without_its_identity_or_trust() {
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    client_row(&db, "pre_registered", "blocked").await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, body) = admin
        .request(
            "PUT",
            "/admin/mcp/clients/501.json",
            &format!(
                "client[name]=Updated+client&client[redirect_uris][]={}&client[client_id]=replacement\
                 &client[trust_state]=approved&client[registration_type]=cimd",
                enc(CORRECTED)
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["client"]["redirect_uris"],
        serde_json::json!([CORRECTED])
    );
    assert_eq!(body["client"]["admin_managed"], true);
    assert_eq!(
        row(&db).await,
        (
            "example-client".into(),
            "Updated client".into(),
            vec![CORRECTED.to_string()],
            "blocked".into(),
            "pre_registered".into(),
            true
        )
    );
    let (custom_type, details): (String, String) =
        sqlx::query_as("SELECT custom_type, details FROM user_histories ORDER BY id DESC LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(custom_type, "mcp_client_updated");
    assert_eq!(
        details,
        format!(
            "client_id: 501\nchanges: {{\"name\" => [\"Example client\", \"Updated client\"], \
             \"redirect_uris\" => [[\"{CALLBACK}\"], [\"{CORRECTED}\"]], \"admin_managed\" => [false, true]}}"
        )
    );

    // Both callbacks kept when one is added.
    let (status, body) = admin
        .request(
            "PUT",
            "/admin/mcp/clients/501.json",
            &format!(
                "client[redirect_uris][]={}&client[redirect_uris][]={}",
                enc(CORRECTED),
                enc(CALLBACK)
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        row(&db).await.2,
        vec![CORRECTED.to_string(), CALLBACK.to_string()]
    );
}

#[tokio::test]
async fn update_refuses_invalid_callbacks_and_moderators() {
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    client_row(&db, "cimd", "approved").await;
    let before = row(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, body) = admin
        .request(
            "PUT",
            "/admin/mcp/clients/501.json",
            "client[name]=Updated+client&client[redirect_uris][]=https%3A%2F%2F",
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(
        body["errors"],
        serde_json::json!(["Redirect uris is invalid"])
    );
    let (status, body) = admin
        .request("PUT", "/admin/mcp/clients/501.json", "client[name]=")
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["errors"], serde_json::json!(["Name can't be blank"]));
    assert_eq!(row(&db).await, before);
    // require(:client), after the client is found.
    let (status, _) = admin
        .request("PUT", "/admin/mcp/clients/501.json", "other=1")
        .await;
    assert_eq!(status, 400);
    let (status, _) = admin
        .request("PUT", "/admin/mcp/clients/999.json", "other=1")
        .await;
    assert_eq!(status, 404);

    // A metadata client renamed becomes admin managed.
    let (status, body) = admin
        .request(
            "PUT",
            "/admin/mcp/clients/501.json",
            "client[name]=Renamed+client",
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["client"]["admin_managed"], true);
    assert_eq!(row(&db).await.4, "cimd");

    sqlx::query("UPDATE users SET moderator = TRUE WHERE username = 'user2'")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut moderator = Client::logged_in(st, "user2").await;
    let (status, _) = moderator
        .request(
            "PUT",
            "/admin/mcp/clients/501.json",
            &format!("client[redirect_uris][]={}", enc(CORRECTED)),
        )
        .await;
    assert_eq!(status, 404);
    assert_eq!(row(&db).await.2, vec![CALLBACK.to_string()]);
}

#[tokio::test]
async fn create_answers_the_post() {
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, body) = admin
        .request(
            "POST",
            "/admin/mcp/clients.json",
            &format!(
                "client[client_id]=https%3A%2F%2F%25&client[name]=Malformed&client[redirect_uris][]={}",
                enc(CALLBACK)
            ),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["client"]["client_id"], "https://%");
    assert_eq!(body["client"]["domain"], serde_json::Value::Null);
}
