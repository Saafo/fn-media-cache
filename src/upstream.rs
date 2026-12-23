//! Transport failover never changes the logical origin used for sessions and cache keys.
use anyhow::Result;
use reqwest::{Client, RequestBuilder, Response, Url};
use serde::Serialize;
use std::{sync::Mutex, time::Duration};

#[derive(Serialize)]
pub struct Outage {
    primary: String,
    active: Option<String>,
}

struct FailoverState {
    origins: Vec<String>,
    active: Option<usize>,
}

pub struct Upstream {
    pub http: Client,
    state: Mutex<FailoverState>,
}

impl Upstream {
    pub fn new(http: Client, origins: Vec<String>) -> Self {
        Self {
            http,
            state: Mutex::new(FailoverState {
                origins,
                active: Some(0),
            }),
        }
    }

    pub fn set_origins(&self, origins: Vec<String>) {
        let mut state = self.state.lock().unwrap();
        let active_origin = state.active.and_then(|i| state.origins.get(i)).cloned();
        state.active = active_origin
            .and_then(|origin| origins.iter().position(|item| item == &origin))
            .or(Some(0));
        state.origins = origins;
    }

    // Route measurements must describe just the endpoint under test.
    pub fn direct(&self) -> Self {
        Self::new(self.http.clone(), Vec::new())
    }

    pub fn outage(&self) -> Option<Outage> {
        let state = self.state.lock().unwrap();
        if state.active == Some(0) {
            return None;
        }
        Some(Outage {
            primary: state.origins.first()?.clone(),
            active: state.active.and_then(|i| state.origins.get(i)).cloned(),
        })
    }

    pub async fn recover_primary(&self) {
        let Some(primary) = self.outage().map(|outage| outage.primary) else {
            return;
        };
        let response = self
            .http
            .get(format!("{primary}/trimcon"))
            .timeout(Duration::from_secs(4))
            .send()
            .await;
        if response.is_ok_and(|r| r.status().is_success()) {
            self.state.lock().unwrap().active = Some(0);
        }
    }

    pub async fn send(&self, builder: RequestBuilder) -> Result<Response> {
        let mut request = builder.build()?;
        let snapshot = {
            let state = self.state.lock().unwrap();
            if state.origins.is_empty()
                || request.url().origin().ascii_serialization() != state.origins[0]
            {
                None
            } else {
                Some((state.origins.clone(), state.active))
            }
        };
        let Some((origins, current)) = snapshot else {
            return Ok(self.http.execute(request).await?);
        };
        let first = current.filter(|&i| i < origins.len()).unwrap_or(0);
        let mut order = std::iter::once(first)
            .chain((0..origins.len()).filter(|i| *i != first))
            .peekable();
        let target = request.url().as_str()[origins[0].len()..].to_string();
        while let Some(i) = order.next() {
            let chosen_origin = &origins[i];
            *request.url_mut() = Url::parse(&format!("{chosen_origin}{target}"))?;
            let next = if order.peek().is_some() {
                request.try_clone()
            } else {
                None
            };
            let send = self.http.execute(request);
            // Only bound time to response headers. A movie body can run for hours.
            let response: Result<Response> = if next.is_some() {
                match tokio::time::timeout(Duration::from_secs(5), send).await {
                    Ok(result) => result.map_err(Into::into),
                    Err(_) => Err(anyhow::anyhow!("upstream headers timed out")),
                }
            } else {
                send.await.map_err(Into::into)
            };
            let failed = response
                .as_ref()
                .map_or(true, |r| matches!(r.status().as_u16(), 502..=504));
            if !failed || next.is_none() {
                let mut state = self.state.lock().unwrap();
                if state.active == current {
                    state.active = (!failed)
                        .then(|| state.origins.iter().position(|item| item == chosen_origin))
                        .flatten();
                }
                return response;
            }
            request = next.unwrap();
        }
        unreachable!("at least one configured origin")
    }
}
