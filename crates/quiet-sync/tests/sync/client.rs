use std::{net::SocketAddr, sync::Arc, time::Duration};

use futures_util::StreamExt;
use quiet_sync::{
    auth::{self, AuthService},
    config::Config,
    db::{
        Database,
        models::{PairKey, User},
    },
    storage::ObjectStore,
    sync::SyncService,
};
use reqwest::{Client, Method, RequestBuilder, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use toasty::create;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest, handshake::client::Request},
};

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct Server {
    addr: SocketAddr,
    http: Client,
    pub db: Database,
    pub auth: AuthService,
    pub sync: SyncService,
    _shutdown: watch::Sender<()>,
}

impl Server {
    pub async fn start(config: Config) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let db = Database::open(&config.database).await.unwrap();
        db.migrate().await.unwrap();
        let store = ObjectStore::open(&config.storage).await.unwrap();
        let auth = AuthService::new(db.clone(), Arc::new(config));
        let (shutdown, mut stop) = watch::channel(());
        let sync = SyncService::new(auth.clone(), store, stop.clone());
        let app = auth::routes(auth.clone()).merge(sync.routes());
        let maintenance = sync.clone();
        tokio::spawn(async move { maintenance.maintain().await });
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop.changed().await;
                })
                .await
                .unwrap();
        });
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap();
        Self {
            addr,
            http,
            db,
            auth,
            sync,
            _shutdown: shutdown,
        }
    }

    pub fn web(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("http://{}/api/{path}", self.addr))
            .header("origin", "http://localhost")
            .header("x-quiet-sync", "1")
    }

    pub async fn account(&self, id: &str) -> String {
        let secret = format!("qk_{}", uuid::Uuid::new_v4().simple());
        let digest = format!("{:x}", Sha256::digest(format!("pair_key\0{secret}")));
        self.db
            .write(None, async |tx| {
                create!(User { user_id: id }).exec(tx).await?;
                create!(PairKey {
                    user_id: id,
                    key_digest: digest,
                    rotated_at: 1
                })
                .exec(tx)
                .await?;
                Ok(())
            })
            .await
            .unwrap();
        secret
    }

    pub async fn pair(&self, secret: &str, name: &str) -> Device {
        let base = format!("http://{}/v1", self.addr);
        let reply = json_reply(
            self.http
                .post(format!("{base}/auth/pair"))
                .header("quiet-protocol", "4")
                .json(
                    &json!({"secret":secret,"platform":"cli","device_id":name,"device_name":name}),
                ),
            200,
        )
        .await;
        Device {
            addr: self.addr,
            http: self.http.clone(),
            token: reply["token"].as_str().unwrap().into(),
        }
    }
}

pub struct Device {
    addr: SocketAddr,
    http: Client,
    token: String,
}

impl Device {
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("http://{}/v1/{path}", self.addr))
            .header("quiet-protocol", "4")
            .bearer_auth(&self.token)
    }

    pub async fn get(&self, path: &str) -> Value {
        json_reply(self.request(Method::GET, path), 200).await
    }

    pub async fn post(&self, path: &str, input: Value, status: u16) -> Value {
        json_reply(self.request(Method::POST, path).json(&input), status).await
    }

    pub fn handshake(&self, path: &str, web: bool) -> Request {
        let query = if web {
            "protocol=4&device=ignored"
        } else {
            "caps=changes,peers"
        };
        let mut req = format!("ws://{}/v1/{path}/live?{query}", self.addr)
            .into_client_request()
            .unwrap();
        let headers = req.headers_mut();
        if web {
            headers.insert("Origin", "https://app.quiet.md".parse().unwrap());
            headers.insert(
                "Sec-WebSocket-Protocol",
                format!("quiet, bearer.{}", self.token).parse().unwrap(),
            );
        } else {
            headers.insert("quiet-protocol", "4".parse().unwrap());
            headers.insert(
                "authorization",
                format!("Bearer {}", self.token).parse().unwrap(),
            );
        }
        req
    }

    pub async fn open(&self, path: &str, web: bool) -> Socket {
        let (socket, response) = connect_async(self.handshake(path, web)).await.unwrap();
        if web {
            assert_eq!(response.headers()["Sec-WebSocket-Protocol"], "quiet");
        }
        socket
    }
}

pub async fn refused(req: Request, status: u16) {
    let Err(Error::Http(response)) = connect_async(req).await else {
        panic!("expected handshake rejection")
    };
    assert_eq!(response.status(), status);
}

pub async fn recv(ws: &mut Socket) -> Message {
    timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

pub async fn text(ws: &mut Socket) -> Value {
    let Message::Text(message) = recv(ws).await else {
        panic!("expected text")
    };
    serde_json::from_str(&message).unwrap()
}

pub async fn unauthorized(ws: &mut Socket) {
    let Message::Close(Some(close)) = recv(ws).await else {
        panic!("expected close")
    };
    assert_eq!(u16::from(close.code), 4401);
}

pub async fn response(req: RequestBuilder, status: u16) -> Response {
    let reply = req.send().await.unwrap();
    assert_eq!(reply.status(), status, "{}", reply.url().path());
    reply
}

pub async fn json_reply(req: RequestBuilder, status: u16) -> Value {
    response(req, status).await.json().await.unwrap()
}
