use std::sync::Mutex;

use crate::settings::DockerProxySettings;

#[derive(Default)]
pub(crate) struct ContainerProxyState {
    settings: Mutex<ContainerProxySettings>,
}

#[derive(Default)]
struct ContainerProxySettings {
    container: DockerProxySettings,
    engine: DockerProxySettings,
}

impl ContainerProxyState {
    pub(crate) fn configure_container(&self, settings: &DockerProxySettings) {
        self.settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .container = settings.clone();
    }

    pub(crate) fn configure_engine(&self, settings: &DockerProxySettings) {
        self.settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .engine = settings.clone();
    }

    /// Resolves the proxy for one container creation. Modes that follow the
    /// system or Engine proxy are evaluated for every request.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn env(&self) -> Vec<String> {
        let (container, engine) = {
            let settings = self
                .settings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (settings.container.clone(), settings.engine.clone())
        };
        container.resolve(Some(&engine)).container_env()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ProxyMode;

    fn manual(http_proxy: &str) -> DockerProxySettings {
        DockerProxySettings {
            mode: ProxyMode::Manual,
            http_proxy: http_proxy.into(),
            https_proxy: http_proxy.into(),
            no_proxy: "localhost,internal.example".into(),
        }
    }

    #[test]
    fn follows_engine_proxy_and_updates_without_restart() {
        let state = ContainerProxyState::default();
        state.configure_container(&DockerProxySettings {
            mode: ProxyMode::SameAsHost,
            ..DockerProxySettings::default()
        });
        state.configure_engine(&manual("http://old-proxy:7890"));
        assert!(state
            .env()
            .contains(&"HTTP_PROXY=http://old-proxy:7890".into()));

        state.configure_engine(&manual("http://new-proxy:7890"));
        let env = state.env();
        assert!(env.contains(&"HTTP_PROXY=http://new-proxy:7890".into()));
        assert!(env.contains(&"https_proxy=http://new-proxy:7890".into()));
        assert!(env.contains(&"NO_PROXY=localhost,internal.example".into()));

        state.configure_container(&DockerProxySettings::default());
        assert!(state.env().is_empty());
    }

    #[test]
    fn manual_container_proxy_is_independent_of_engine_proxy() {
        let state = ContainerProxyState::default();
        state.configure_engine(&manual("http://engine-proxy:7890"));
        state.configure_container(&manual("http://container-proxy:7890"));

        let env = state.env();
        assert!(env.contains(&"HTTP_PROXY=http://container-proxy:7890".into()));
        assert!(env.iter().all(|entry| !entry.contains("engine-proxy")));
    }
}
