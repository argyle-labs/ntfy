plugin_toolkit::instrument::bootstrap!();

use plugin_toolkit::plugin::PluginServer;

fn main() -> plugin_toolkit::anyhow::Result<()> {
    PluginServer::named("ntfy", plugin_toolkit::plugin_version!())
        .service(ntfy::NtfyService)
        .notify(ntfy::NtfyProvider)
        .instance_config::<ntfy::NtfyInstance>()
        .serve()
}
