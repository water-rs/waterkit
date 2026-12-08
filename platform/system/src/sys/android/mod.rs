use crate::{ConnectionType, ConnectivityInfo, SystemError, SystemLoad, ThermalState};
use jni::objects::{Global, JLongArray, JObject, JValue, JValueOwned};
use jni::signature::MethodSignature;
use jni::strings::JNIStr;
use jni::{Env, jni_sig, jni_str};
use waterkit_build::{
    AndroidError, DexHelper, NativeChannel, PeerError, describe_jni_error, dex_helper,
    with_android_context,
};

/// `com.waterkit.system.SystemHelper`, compiled into the app's DEX by the
/// packager and resolved through the application's `ClassLoader`.
static HELPER: DexHelper = dex_helper!("com.waterkit.system.SystemHelper");

/// `com.waterkit.system.ConnectivityWatch`, the default-network callback.
static WATCH: DexHelper = dex_helper!("com.waterkit.system.ConnectivityWatch");

impl From<AndroidError> for SystemError {
    fn from(error: AndroidError) -> Self {
        Self::Platform(error.to_string())
    }
}

/// Builds the error for the JNI call `call` failing with `error`, carrying the
/// Java exception it threw.
fn jni_error(env: &Env<'_>, call: &str, error: jni::errors::Error) -> SystemError {
    SystemError::Platform(format!("{call}: {}", describe_jni_error(env, error)))
}

/// Calls the static `SystemHelper.<method>(Context)`.
fn call_helper<'local>(
    env: &mut Env<'local>,
    context: &JObject<'_>,
    method: &'static JNIStr,
    signature: &MethodSignature<'_, '_>,
) -> Result<JValueOwned<'local>, SystemError> {
    let helper = HELPER
        .class(env, context)
        .map_err(|error| SystemError::Platform(format!("SystemHelper.{method}: {error}")))?;
    env.call_static_method(helper, method, signature, &[JValue::Object(context)])
        .map_err(|error| jni_error(env, &format!("SystemHelper.{method}"), error))
}

/// Calls a `SystemHelper` method that returns an object, failing on `null`.
fn call_helper_object<'local>(
    env: &mut Env<'local>,
    context: &JObject<'_>,
    method: &'static JNIStr,
    signature: &MethodSignature<'_, '_>,
) -> Result<Option<JObject<'local>>, SystemError> {
    let value = call_helper(env, context, method, signature)?;
    let object = value
        .l()
        .map_err(|error| jni_error(env, &format!("SystemHelper.{method}"), error))?;
    Ok((!object.is_null()).then_some(object))
}

/// The network an Android connection runs over: the active `Network`'s
/// handle.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NetworkId {
    handle: i64,
}

async fn connectivity() -> Result<ConnectivityInfo, SystemError> {
    let [transport, handle] = with_android_context(|env, context| {
        let failed = |env: &Env<'_>, error| jni_error(env, "SystemHelper.getConnectivity", error);
        let value = call_helper(
            env,
            context,
            jni_str!("getConnectivity"),
            &jni_sig!("(Landroid/content/Context;)[J"),
        )?;
        let array = value.l().map_err(|error| failed(env, error))?;
        let array = JLongArray::cast_local(env, array).map_err(|error| failed(env, error))?;
        let mut reading = [0_i64; 2];
        array
            .get_region(env, 0, &mut reading)
            .map_err(|error| failed(env, error))?;
        Ok::<_, SystemError>(reading)
    })?;

    let connection_type = match transport {
        0 => ConnectionType::None,
        1 => ConnectionType::Wifi,
        2 => ConnectionType::Cellular,
        3 => ConnectionType::Ethernet,
        4 => ConnectionType::Bluetooth,
        5 => ConnectionType::Vpn,
        6 => ConnectionType::Other,
        other => {
            return Err(SystemError::Platform(format!(
                "SystemHelper.getConnectivity returned unknown transport {other}"
            )));
        }
    };
    let connected = connection_type != ConnectionType::None;
    Ok(ConnectivityInfo::new(
        connection_type,
        connected,
        connected.then_some(NetworkId { handle }),
    ))
}

pub fn thermal_state() -> Result<Option<ThermalState>, SystemError> {
    let status = with_android_context(|env, context| {
        let Some(status) = call_helper_object(
            env,
            context,
            jni_str!("getThermalState"),
            &jni_sig!("(Landroid/content/Context;)Ljava/lang/Integer;"),
        )?
        else {
            return Ok(None);
        };
        env.call_method(&status, jni_str!("intValue"), jni_sig!("()I"), &[])
            .and_then(JValueOwned::i)
            .map(Some)
            .map_err(|error| jni_error(env, "Integer.intValue", error))
    })?;

    // `PowerManager.THERMAL_STATUS_*`.
    status
        .map(|status| match status {
            0 => Ok(ThermalState::Nominal),
            1 | 2 => Ok(ThermalState::Fair),
            3 => Ok(ThermalState::Serious),
            4..=6 => Ok(ThermalState::Critical),
            other => Err(SystemError::Platform(format!(
                "PowerManager reported unknown thermal status {other}"
            ))),
        })
        .transpose()
}

#[expect(
    clippy::unused_async,
    reason = "the facade calls every platform's backend through the same async signature; Android's helper call completes synchronously"
)]
pub async fn load() -> Result<SystemLoad, SystemError> {
    let (used, total) = with_android_context(|env, context| {
        let memory = call_helper_object(
            env,
            context,
            jni_str!("getMemoryLoad"),
            &jni_sig!("(Landroid/content/Context;)Lcom/waterkit/system/SystemHelper$MemoryLoad;"),
        )?
        .ok_or_else(|| {
            SystemError::Platform(String::from("SystemHelper.getMemoryLoad returned null"))
        })?;
        let mut field = |name: &'static JNIStr| {
            env.get_field(&memory, name, jni_sig!("J"))
                .and_then(JValueOwned::j)
                .map_err(|error| jni_error(env, &format!("SystemHelper$MemoryLoad.{name}"), error))
        };
        Ok::<_, SystemError>((field(jni_str!("used"))?, field(jni_str!("total"))?))
    })?;

    let bytes = |value: i64, what: &str| {
        u64::try_from(value).map_err(|_| {
            SystemError::Platform(format!(
                "ActivityManager reported negative {what} memory {value}"
            ))
        })
    };
    // Android does not expose system-wide CPU statistics to applications:
    // `/proc/stat` has been closed to them since Android 8.
    Ok(SystemLoad::new(
        None,
        bytes(used, "used")?,
        bytes(total, "total")?,
    ))
}

/// A registered `ConnectivityWatch`; dropping it unregisters the callback.
struct Watch {
    watch: Global<JObject<'static>>,
    signals: futures::channel::mpsc::UnboundedReceiver<Result<String, PeerError>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let closed = with_android_context(|env, _context| {
            env.call_method(self.watch.as_obj(), jni_str!("close"), jni_sig!("()V"), &[])
                .map(drop)
                .map_err(|error| jni_error(env, "ConnectivityWatch.close", error))
        });
        if let Err(error) = closed {
            tracing::error!(%error, "unregistering the default-network callback failed");
        }
    }
}

impl futures::Stream for Watch {
    type Item = Result<(), SystemError>;

    fn poll_next(
        mut self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Self::Item>> {
        use futures::StreamExt as _;
        self.signals.poll_next_unpin(cx).map(|signal| {
            signal.map(|signal| {
                signal.map(drop).map_err(|error| {
                    SystemError::Platform(format!("ConnectivityWatch failed: {error}"))
                })
            })
        })
    }
}

#[expect(
    clippy::unused_async,
    reason = "follow takes the watch as a future, the shape Linux needs for its bus connection"
)]
async fn watch() -> Result<Watch, SystemError> {
    with_android_context(|env, context| {
        let (channel, signals) = NativeChannel::<String>::new(env)?;
        let class = WATCH
            .class(env, context)
            .map_err(|error| SystemError::Platform(format!("ConnectivityWatch: {error}")))?;
        let watch = env
            .new_object(
                class,
                jni_sig!("(Landroid/content/Context;Lwaterkit/build/NativeChannel;)V"),
                &[JValue::Object(context), JValue::Object(channel.as_obj())],
            )
            .map_err(|error| jni_error(env, "ConnectivityWatch.<init>", error))?;
        let watch = env
            .new_global_ref(watch)
            .map_err(|error| jni_error(env, "retain ConnectivityWatch", error))?;
        Ok(Watch { watch, signals })
    })
}

pub fn connectivity_changes()
-> impl futures::Stream<Item = Result<ConnectivityInfo, SystemError>> + Send + 'static {
    super::follow::follow(watch(), connectivity)
}
