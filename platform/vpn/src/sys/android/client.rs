//! The app's side: `VpnClient.kt` binds to the service in the same process,
//! whose status arrives as JSON through a native channel, and starts or
//! stops it through intents.

use jni::objects::{Global, JObject, JValue};
use jni::{jni_sig, jni_str};
use tokio::sync::watch;
use waterkit_build::{
    DexHelper, NativeChannel, dex_helper, start_activity_for_result, with_android_context,
};
use waterkit_core::{Subscribed, SubscribedSink, subscribed};

use super::service::SECRET_SERVICE;
use crate::control::{Answer, Request};
use crate::{Disconnect, Traffic, VpnError, VpnStatus};

/// `waterkit.vpn.VpnClient`, compiled into the app's DEX by `water`.
static CLIENT: DexHelper = dex_helper!("waterkit.vpn.VpnClient");

fn platform(context: &str, error: impl std::fmt::Display) -> VpnError {
    VpnError::Platform(format!("{context}: {error}"))
}

/// What the status thread hears.
enum Message {
    Status(VpnStatus),
    Sink(SubscribedSink<VpnStatus>),
}

/// A binding to the profile's service.
pub struct Client {
    profile: String,
    helper: Global<JObject<'static>>,
    latest: watch::Receiver<VpnStatus>,
    messages: std::sync::mpsc::Sender<Message>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let closed = with_android_context(|env, _| {
            env.call_method(&*self.helper, jni_str!("close"), jni_sig!("()V"), &[])
                .map(drop)
                .map_err(|error| platform("VpnClient.close", error))
        });
        if let Err(error) = closed {
            tracing::error!(%error, "closing the VPN client failed");
        }
    }
}

impl Client {
    /// Binds to the service; its current status arrives once bound.
    pub fn connect(name: &str) -> Result<Self, VpnError> {
        let (helper, signals) = with_android_context(|env, context| {
            let (channel, signals) = NativeChannel::<String>::new(env)
                .map_err(|error| platform("creating the status channel", error))?;
            let class = CLIENT
                .class(env, context)
                .map_err(|error| platform("VpnClient", error))?;
            let helper = env
                .new_object(
                    class,
                    jni_sig!("(Landroid/content/Context;Lwaterkit/build/NativeChannel;)V"),
                    &[JValue::Object(context), JValue::Object(channel.as_obj())],
                )
                .map_err(|error| platform("VpnClient.<init>", error))?;
            let helper = env
                .new_global_ref(helper)
                .map_err(|error| platform("retaining VpnClient", error))?;
            Ok::<_, VpnError>((helper, signals))
        })?;
        let (latest_tx, latest) = watch::channel(VpnStatus::Disconnected(None));
        let (messages, heard) = std::sync::mpsc::channel();
        let forward = messages.clone();
        std::thread::Builder::new()
            .name("waterkit-vpn status".to_owned())
            .spawn(move || {
                for signal in futures::executor::block_on_stream(signals) {
                    let status = signal.map_err(|error| error.to_string()).and_then(|json| {
                        serde_json::from_str(&json).map_err(|error| error.to_string())
                    });
                    match status {
                        Ok(status) => {
                            if forward.send(Message::Status(status)).is_err() {
                                return;
                            }
                        }
                        Err(error) => {
                            tracing::error!(%error, "reading the service's status failed")
                        }
                    }
                }
            })
            .map_err(|error| platform("starting the status thread", error))?;
        std::thread::Builder::new()
            .name("waterkit-vpn subscribers".to_owned())
            .spawn(move || {
                let mut sinks: Vec<SubscribedSink<VpnStatus>> = Vec::new();
                for message in heard {
                    match message {
                        Message::Status(status) => {
                            for sink in &sinks {
                                sink.set(status.clone());
                            }
                            latest_tx.send_replace(status);
                        }
                        Message::Sink(sink) => {
                            sink.set(latest_tx.borrow().clone());
                            sinks.push(sink);
                        }
                    }
                }
            })
            .map_err(|error| platform("starting the subscriber thread", error))?;
        Ok(Self {
            profile: name.to_owned(),
            helper,
            latest,
            messages,
        })
    }

    /// Asks for consent when the app is not yet the VPN.
    async fn prepare(&self) -> Result<(), VpnError> {
        let pending = with_android_context(|env, _| {
            let intent = env
                .call_method(
                    &*self.helper,
                    jni_str!("prepare"),
                    jni_sig!("()Landroid/content/Intent;"),
                    &[],
                )
                .and_then(|value| value.l())
                .map_err(|error| platform("VpnService.prepare", error))?;
            if intent.is_null() {
                return Ok(None);
            }
            start_activity_for_result(env, &intent)
                .map(Some)
                .map_err(|error| platform("asking for VPN consent", error))
        })?;
        let Some(pending) = pending else {
            return Ok(());
        };
        match pending.await {
            Ok(result) if result.code() == waterkit_build::ResultCode::Ok => Ok(()),
            Ok(_) => Err(VpnError::Refused(
                "the user did not allow the VPN".to_owned(),
            )),
            Err(error) => Err(platform("asking for VPN consent", error)),
        }
    }

    /// Waits for the next connected or disconnected status.
    async fn settled(&self) -> Answer {
        let mut latest = self.latest.clone();
        latest.mark_unchanged();
        loop {
            if latest.changed().await.is_err() {
                return Answer::Stopped(Disconnect::System);
            }
            let current = latest.borrow_and_update().clone();
            match current {
                VpnStatus::Connected { .. } => return Answer::Done,
                VpnStatus::Disconnected(Some(reason)) => return Answer::Stopped(reason),
                _ => {}
            }
        }
    }

    /// `VpnClient.start(profile, config, options, title, body)`.
    fn start(
        &self,
        config: &str,
        options: &str,
        title: Option<&str>,
        body: Option<&str>,
    ) -> Result<(), VpnError> {
        with_android_context(|env, _| {
            let mut text = |value: Option<&str>| -> Result<JObject<'_>, VpnError> {
                value.map_or(Ok(JObject::null()), |value| {
                    env.new_string(value)
                        .map(JObject::from)
                        .map_err(|error| platform("a string", error))
                })
            };
            let values = [
                text(Some(&self.profile))?,
                text(Some(config))?,
                text(Some(options))?,
                text(title)?,
                text(body)?,
            ];
            let arguments: Vec<JValue<'_>> = values.iter().map(JValue::Object).collect();
            env.call_method(
                &*self.helper,
                jni_str!("start"),
                jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V"),
                &arguments,
            )
            .map(drop)
            .map_err(|error| platform("VpnClient.start", error))
        })
    }

    /// `VpnClient.stop()`.
    fn stop(&self) -> Result<(), VpnError> {
        with_android_context(|env, _| {
            env.call_method(&*self.helper, jni_str!("stop"), jni_sig!("()V"), &[])
                .map(drop)
                .map_err(|error| platform("VpnClient.stop", error))
        })
    }

    pub async fn request(&self, request: Request) -> Result<Answer, VpnError> {
        match request {
            Request::Connect {
                config,
                secret,
                options,
            } => {
                self.prepare().await?;
                match secret {
                    Some(secret) => {
                        waterkit_secret::SecretManager::set(SECRET_SERVICE, &self.profile, &secret)
                            .await
                    }
                    None => {
                        waterkit_secret::SecretManager::delete(SECRET_SERVICE, &self.profile).await
                    }
                }
                .map_err(|error| platform("storing the profile's secret failed", error))?;
                let options_json = serde_json::to_string(&options)
                    .map_err(|error| VpnError::Config(error.to_string()))?;
                let notice = options.notice.as_ref();
                let settled = self.settled();
                self.start(
                    &config.to_string(),
                    &options_json,
                    notice.map(|notice| notice.title.as_str()),
                    notice.map(|notice| notice.body.as_str()),
                )?;
                Ok(settled.await)
            }
            Request::Disconnect => {
                if matches!(self.latest(), VpnStatus::Disconnected(_)) {
                    return Ok(Answer::Done);
                }
                self.stop()?;
                let mut latest = self.latest.clone();
                while !matches!(*latest.borrow_and_update(), VpnStatus::Disconnected(_)) {
                    if latest.changed().await.is_err() {
                        break;
                    }
                }
                Ok(Answer::Done)
            }
            Request::Traffic => {
                let json = with_android_context(|env, _| {
                    let value = env
                        .call_method(
                            &*self.helper,
                            jni_str!("traffic"),
                            jni_sig!("()Ljava/lang/String;"),
                            &[],
                        )
                        .and_then(|value| value.l())
                        .map_err(|error| platform("VpnClient.traffic", error))?;
                    waterkit_build::decode_string(env, &value)
                        .map_err(|error| platform("VpnClient.traffic", error))
                })?;
                let traffic: Traffic = serde_json::from_str(&json)
                    .map_err(|error| platform("the service's traffic does not decode", error))?;
                Ok(Answer::Traffic(traffic))
            }
        }
    }

    /// Disconnects and removes the profile's secret.
    pub async fn remove(&self) -> Result<(), VpnError> {
        self.request(Request::Disconnect).await?;
        waterkit_secret::SecretManager::delete(SECRET_SERVICE, &self.profile)
            .await
            .map_err(|error| platform("removing the profile's secret failed", error))
    }

    /// The status, updated on every change.
    pub fn status(&self) -> Subscribed<VpnStatus> {
        let (status, sink) = subscribed(VpnStatus::Disconnected(None));
        let _ = self.messages.send(Message::Sink(sink));
        status
    }

    /// The latest status.
    pub fn latest(&self) -> VpnStatus {
        self.latest.borrow().clone()
    }
}
