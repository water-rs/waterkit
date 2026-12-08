//! Cross-platform VPN tunnels.
//!
//! waterkit runs the tunnel; the app brings the protocol. A protocol
//! implements [`Tunnel`] when its library owns its sockets, or [`Datagram`]
//! when it is a sans-IO state machine, and the platform host does the rest:
//! it creates the virtual interface, applies the [`TunnelSettings`],
//! forwards packets, reconnects once when the network changes, stops when
//! asked and counts traffic.

mod capabilities;
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "windows",
    target_vendor = "apple"
))]
mod control;
mod error;
mod host;
mod network;
mod profile;
mod protocol;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod service;
mod settings;
mod status;
mod sys;
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
mod vpn;

pub use capabilities::{VpnCapabilities, capabilities};
pub use error::{TunnelError, VpnError};
pub use network::Network;
pub use profile::{Notice, OnDemandRule, Profile};
pub use protocol::{Datagram, Io, Protocol, Tunnel};
pub use settings::{AppFilter, Dns, HttpProxy, IntoIpNet, TunnelSettings};
pub use status::{Disconnect, Traffic, VpnStatus};
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub use vpn::Vpn;

pub use ipnet;

/// Implementation details `export!` expands to.
#[doc(hidden)]
pub mod __private {
    pub use crate::host::{AsDatagram, AsTunnel};
    #[cfg(target_os = "linux")]
    pub use crate::sys::linux::service::{datagram_main, tunnel_main};

    /// What the Android arm of `export!` names.
    #[cfg(target_os = "android")]
    pub mod android {
        pub use jni;

        pub use crate::sys::android::service::{revoke, start, stop, traffic};
    }

    /// What the Apple arm of `export!` names.
    #[cfg(target_vendor = "apple")]
    pub mod apple {
        pub use block2::DynBlock;
        pub use objc2;
        pub use objc2_foundation::{NSData, NSDictionary, NSError, NSObject, NSString};
        pub use objc2_network_extension::{NEPacketTunnelProvider, NEProviderStopReason};
        pub use waterui_meta;

        pub use crate::sys::apple::provider::Provider;

        /// The `.wmeta` record `water` packages the provider from
        /// (`waterui_meta::network_extension`): the class `export!` defines
        /// and the C symbol that registers it, both spelled as in `export!`.
        pub const PROVIDER_RECORD_NAME: &[u8] = b"waterui_meta_network_extension_packet_tunnel";
        pub const PROVIDER_PAYLOAD: &[u8] =
            b"v1\nWaterkitPacketTunnelProvider\nwaterkit_vpn_register_provider";
        pub const PROVIDER_RECORD_LEN: usize =
            PROVIDER_RECORD_NAME.len() + PROVIDER_PAYLOAD.len() + 2;
    }
}

/// Exports `T` as the app's tunnel: `export!(MyTunnel)` for a [`Tunnel`],
/// `export!(datagram: MyWireGuard)` for a [`Datagram`]. It emits the entry
/// the platform's packaged host runs.
#[macro_export]
macro_rules! export {
    (datagram: $protocol:ty) => {
        $crate::__export_entry!(datagram_main, AsDatagram, $protocol);
    };
    ($protocol:ty) => {
        $crate::__export_entry!(tunnel_main, AsTunnel, $protocol);
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __export_entry {
    ($main:ident, $shape:ident, $protocol:ty) => {
        /// The service entry `water` packages the VPN host from.
        #[cfg(target_os = "linux")]
        #[unsafe(no_mangle)]
        pub extern "C" fn waterkit_vpn_service_main() -> i32 {
            $crate::__private::$main::<$protocol>()
        }

        #[cfg(target_os = "android")]
        const _: () = {
            use $crate::__private::android::jni::EnvUnowned;
            use $crate::__private::android::jni::errors::ThrowRuntimeExAndDefault;
            use $crate::__private::android::jni::objects::{JObject, JString};

            /// `WaterkitVpnService.nativeStart`.
            #[unsafe(no_mangle)]
            extern "system" fn Java_waterkit_vpn_WaterkitVpnService_nativeStart<'c>(
                mut env: EnvUnowned<'c>,
                this: JObject<'c>,
                profile: JString<'c>,
                config: JString<'c>,
                _options: JString<'c>,
            ) -> i64 {
                env.with_env(
                    |env| -> $crate::__private::android::jni::errors::Result<i64> {
                        Ok($crate::__private::android::start::<
                            $crate::__private::$shape<$protocol>,
                        >(env, &this, &profile, &config))
                    },
                )
                .resolve::<ThrowRuntimeExAndDefault>()
            }

            /// `WaterkitVpnService.nativeStop`.
            #[unsafe(no_mangle)]
            extern "system" fn Java_waterkit_vpn_WaterkitVpnService_nativeStop<'c>(
                _env: EnvUnowned<'c>,
                _this: JObject<'c>,
                handle: i64,
            ) {
                // SAFETY: the service passes the handle `nativeStart`
                // returned, once.
                unsafe { $crate::__private::android::stop(handle) }
            }

            /// `WaterkitVpnService.nativeRevoke`.
            #[unsafe(no_mangle)]
            extern "system" fn Java_waterkit_vpn_WaterkitVpnService_nativeRevoke<'c>(
                _env: EnvUnowned<'c>,
                _this: JObject<'c>,
                handle: i64,
            ) {
                // SAFETY: a live handle from `nativeStart`.
                unsafe { $crate::__private::android::revoke(handle) }
            }

            /// `WaterkitVpnService.nativeTraffic`.
            #[unsafe(no_mangle)]
            extern "system" fn Java_waterkit_vpn_WaterkitVpnService_nativeTraffic<'c>(
                mut env: EnvUnowned<'c>,
                _this: JObject<'c>,
                handle: i64,
            ) -> JString<'c> {
                env.with_env(
                    |env| -> $crate::__private::android::jni::errors::Result<JString<'c>> {
                        // SAFETY: a live handle from `nativeStart`.
                        let json = unsafe { $crate::__private::android::traffic(handle) };
                        env.new_string(json)
                    },
                )
                .resolve::<ThrowRuntimeExAndDefault>()
            }
        };

        #[cfg(target_vendor = "apple")]
        const _: () = {
            use __apple::objc2::{DefinedClass as _, Message as _};
            use $crate::__private::apple as __apple;

            __apple::objc2::define_class!(
                // SAFETY: the provider subclasses `NEPacketTunnelProvider`,
                // overriding only its documented entry points.
                #[unsafe(super(__apple::NEPacketTunnelProvider))]
                #[name = "WaterkitPacketTunnelProvider"]
                #[ivars = __apple::Provider]
                struct __WaterkitPacketTunnelProvider;

                impl __WaterkitPacketTunnelProvider {
                    #[unsafe(method_id(init))]
                    fn init(
                        this: __apple::objc2::rc::Allocated<Self>,
                    ) -> Option<__apple::objc2::rc::Retained<Self>> {
                        let this = this.set_ivars(__apple::Provider::new::<
                            $crate::__private::$shape<$protocol>,
                        >());
                        // SAFETY: `init` of the superclass.
                        unsafe { __apple::objc2::msg_send![super(this), init] }
                    }

                    #[unsafe(method(startTunnelWithOptions:completionHandler:))]
                    fn start(
                        &self,
                        _options: Option<
                            &__apple::NSDictionary<__apple::NSString, __apple::NSObject>,
                        >,
                        done: &__apple::DynBlock<dyn Fn(*mut __apple::NSError)>,
                    ) {
                        let provider = __apple::objc2::rc::Retained::into_super(self.retain());
                        self.ivars().start(provider, done);
                    }

                    #[unsafe(method(stopTunnelWithReason:completionHandler:))]
                    fn stop(
                        &self,
                        _reason: __apple::NEProviderStopReason,
                        done: &__apple::DynBlock<dyn Fn()>,
                    ) {
                        self.ivars().stop(done);
                    }

                    #[unsafe(method(handleAppMessage:completionHandler:))]
                    fn message(
                        &self,
                        _message: &__apple::NSData,
                        reply: Option<&__apple::DynBlock<dyn Fn(*mut __apple::NSData)>>,
                    ) {
                        self.ivars().message(reply);
                    }
                }
            );

            /// Registers the provider class before the system looks it up
            /// by name; `water` calls it from the extension's entry.
            #[unsafe(no_mangle)]
            extern "C" fn waterkit_vpn_register_provider() {
                let _ = <__WaterkitPacketTunnelProvider as __apple::objc2::ClassType>::class();
            }

            __apple::waterui_meta::dir_static! {
                static __WATERKIT_VPN_PROVIDER: [u8; __apple::PROVIDER_RECORD_LEN] =
                    __apple::waterui_meta::dir_entry::<{ __apple::PROVIDER_RECORD_LEN }>(
                        __apple::PROVIDER_RECORD_NAME,
                        __apple::PROVIDER_PAYLOAD,
                    );
            }
        };
    };
}
