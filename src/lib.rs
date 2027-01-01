use plugin_toolkit::anyhow::Result;
use plugin_toolkit::contract::config::OrcaEnv;
use plugin_toolkit::http::{Client as HttpClient, HttpError};
use plugin_toolkit::instances::{instances, InstanceConfig, PluginInstance};
use plugin_toolkit::notify::{
    Backend, BackendError, Event, MessageRef, NotifyEndpoint, NotifyProvider, Severity,
};
use plugin_toolkit::secrets::get_required;
use plugin_toolkit::service::{Runtime, ServiceBackend, ServiceCapability};
use plugin_toolkit::tool_manifest::minimal_ctx;
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct NtfyService;

impl ServiceBackend for NtfyService {
    fn provider(&self) -> &str {
        "ntfy"
    }

    fn runtimes(&self) -> Vec<Runtime> {
        vec![Runtime::Docker, Runtime::Podman, Runtime::Lxc, Runtime::Vm]
    }

    fn capabilities(&self) -> Vec<ServiceCapability> {
        vec![
            ServiceCapability::Deploy,
            ServiceCapability::Backup,
            ServiceCapability::Restore,
            ServiceCapability::Configure,
            ServiceCapability::Status,
        ]
    }

    fn default_port(&self) -> u16 {
        80
    }

    fn data_paths(&self) -> Vec<String> {
        vec!["/etc/ntfy".to_string()]
    }
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct NtfyInstance {
    pub base_url: String,
    pub topic: String,
}

impl InstanceConfig for NtfyInstance {
    const PLUGIN: &'static str = "ntfy";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NtfyPriority {
    Default,
    High,
    Urgent,
}

impl NtfyPriority {
    fn for_severity(severity: Severity) -> Self {
        match severity {
            Severity::Info => Self::Default,
            Severity::Warn => Self::High,
            Severity::Error | Severity::Critical => Self::Urgent,
        }
    }

    fn header(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::High => "high",
            Self::Urgent => "urgent",
        }
    }
}

#[derive(Clone)]
pub struct NtfyClient {
    base_url: String,
    topic: String,
    token: Option<String>,
    http: HttpClient,
}

impl NtfyClient {
    pub fn new(base_url: &str, topic: &str, token: Option<String>) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            topic: topic.to_owned(),
            token,
            http: HttpClient::new(),
        }
    }

    pub async fn send(
        &self,
        title: &str,
        markdown: &str,
        priority: NtfyPriority,
        tags: &[&str],
        click: Option<&str>,
    ) -> Result<u16, HttpError> {
        let endpoint = format!(
            "{}/{}",
            self.base_url,
            plugin_toolkit::url::encode(&self.topic)
        );
        let mut req = self
            .http
            .post(&endpoint)
            .bytes(markdown.as_bytes().to_vec(), "text/markdown; charset=utf-8")
            .header("X-Markdown", "yes")
            .header("X-Title", title)
            .header("X-Priority", priority.header())
            .header("X-Tags", tags.join(","));
        if let Some(click) = click {
            req = req.header("X-Click", click);
        }
        if let Some(token) = &self.token {
            req = req.bearer(token);
        }
        Ok(req.send().await?.status)
    }
}

pub struct NtfyBackend {
    name: String,
    client: NtfyClient,
}

fn render_body(event: &Event) -> String {
    let mut sections = Vec::new();
    if let Some(host) = &event.host {
        sections.push(format!("**host:** `{host}`"));
    }
    if !event.body.is_empty() {
        sections.push(event.body.clone());
    }
    if !event.fields.is_empty() {
        let fields: Vec<String> = event
            .fields
            .iter()
            .map(|f| format!("- **{}:** {}", f.key, f.value))
            .collect();
        sections.push(fields.join("\n"));
    }
    sections.push(format!("_via {}_", event.source));
    sections.join("\n\n")
}

#[plugin_toolkit::prelude::orca::seam]
impl Backend for NtfyBackend {
    fn name(&self) -> &str {
        &self.name
    }

    async fn emit(&self, event: &Event) -> Result<MessageRef, BackendError> {
        let status = self
            .client
            .send(
                &event.title,
                &render_body(event),
                NtfyPriority::for_severity(event.severity),
                &[event.severity.emoji_tag(), event.class.emoji_tag()],
                event.click.as_deref(),
            )
            .await
            .map_err(|e| BackendError::Transport(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(BackendError::Transport(format!("ntfy returned status {status}")));
        }
        Ok(MessageRef::new(self.name.clone(), format!("ntfy:{status}")))
    }
}

fn enabled_instances() -> Result<Vec<PluginInstance<NtfyInstance>>> {
    let mut ctx = minimal_ctx(OrcaEnv::default());
    ctx.set_plugin_principal(NtfyInstance::PLUGIN);
    Ok(instances::<NtfyInstance>(&ctx)?
        .into_iter()
        .filter(|i| i.enabled)
        .collect())
}

fn backend_for(instance: PluginInstance<NtfyInstance>) -> Result<NtfyBackend> {
    let token = instance
        .secrets
        .get("token")
        .map(|decl| get_required(&decl.path.to_string()))
        .transpose()?
        .map(|s| s.expose_secret().clone());
    Ok(NtfyBackend {
        client: NtfyClient::new(&instance.config.base_url, &instance.config.topic, token),
        name: instance.name,
    })
}

pub struct NtfyProvider;

impl NotifyProvider for NtfyProvider {
    fn endpoints(&self) -> Vec<NotifyEndpoint> {
        enabled_instances()
            .unwrap_or_default()
            .into_iter()
            .map(|i| NotifyEndpoint {
                name: i.name,
                base_url: i.config.base_url,
            })
            .collect()
    }

    fn backend(&self, endpoint: &str) -> Option<Box<dyn Backend>> {
        let instance = enabled_instances()
            .ok()?
            .into_iter()
            .find(|i| i.name == endpoint)?;
        backend_for(instance)
            .ok()
            .map(|b| Box::new(b) as Box<dyn Backend>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn send_posts_markdown_to_topic_with_headers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/homelab"))
            .and(header("x-title", "alert"))
            .and(header("x-priority", "high"))
            .and(header("x-markdown", "yes"))
            .and(header("authorization", "Bearer abc"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let client = NtfyClient::new(&server.uri(), "homelab", Some("abc".into()));
        let status = client
            .send("alert", "disk full", NtfyPriority::High, &["warning"], None)
            .await
            .unwrap();
        assert_eq!(status, 200);
    }

    #[test]
    fn severity_maps_to_priority() {
        assert_eq!(NtfyPriority::for_severity(Severity::Info), NtfyPriority::Default);
        assert_eq!(NtfyPriority::for_severity(Severity::Critical), NtfyPriority::Urgent);
    }
}
