//! Security keys: touch a YubiKey to reach a host enrolled with it (`rb-host key enroll`),
//! from any browser, with no code. WebAuthn's `prf` extension gives the key's secret; HP2P
//! derives everything else from it (see hp2p's `key` module). The secret stays in memory.
use anyhow::{anyhow, Result};
use js_sys::{Array, Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

/// What rb-host enrolls as (`KEY_APP` in the host).
pub const APP: &str = "remote-browser";

fn set(o: &Object, k: &str, v: impl Into<JsValue>) {
    let _ = Reflect::set(o, &k.into(), &v.into());
}

fn get(o: &JsValue, k: &str) -> JsValue {
    Reflect::get(o, &k.into()).unwrap_or(JsValue::UNDEFINED)
}

fn js_err(e: JsValue) -> anyhow::Error {
    let name = get(&e, "name").as_string().unwrap_or_default();
    if name == "NotAllowedError" {
        return anyhow!("the key didn't answer (cancelled, timed out, or it isn't set up for this site yet)");
    }
    if name == "SecurityError" {
        return anyhow!("this page can't use security keys for the HP2P Worker's site");
    }
    anyhow!("{}", get(&e, "message").as_string().unwrap_or_else(|| format!("{e:?}")))
}

/// Ask the key for its secret (PIN, then a touch) and make the key identity from it.
pub async fn touch(worker: &str) -> Result<hp2p::KeyIdentity> {
    let rp = hp2p::key::rp_id(&hp2p::Options::new(worker.to_string())).await?;
    let bytes = touch_prf(worker).await?;
    hp2p::KeyIdentity::from_prf(worker, &rp, &bytes)
}

/// Ask the key for its secret (PIN, then a touch): the PRF output itself.
pub async fn touch_prf(worker: &str) -> Result<Vec<u8>> {
    let rp = hp2p::key::rp_id(&hp2p::Options::new(worker.to_string())).await?;
    let win = web_sys::window().ok_or_else(|| anyhow!("no window"))?;
    let creds = get(&win.navigator().into(), "credentials");
    if creds.is_undefined() {
        return Err(anyhow!("this browser can't use security keys"));
    }
    let mut challenge = [0u8; 32];
    getrandom(&mut challenge);
    let pk = Object::new();
    set(&pk, "challenge", Uint8Array::from(&challenge[..]));
    set(&pk, "rpId", rp.as_str());
    set(&pk, "userVerification", "required");
    set(&pk, "allowCredentials", Array::new());
    set(&pk, "timeout", 120_000);
    let first = Object::new();
    set(&first, "first", Uint8Array::from(hp2p::key::PRF_INPUT.as_bytes()));
    let prf = Object::new();
    set(&prf, "eval", first);
    let ext = Object::new();
    set(&ext, "prf", prf);
    set(&pk, "extensions", ext);
    let opts = Object::new();
    set(&opts, "publicKey", pk);
    let getf: js_sys::Function = get(&creds, "get").dyn_into().map_err(|_| anyhow!("this browser can't use security keys"))?;
    let promise: js_sys::Promise = getf.call1(&creds, &opts).map_err(js_err)?.dyn_into().map_err(|_| anyhow!("no promise"))?;
    let cred = JsFuture::from(promise).await.map_err(js_err)?;
    let results: js_sys::Function = get(&cred, "getClientExtensionResults").dyn_into().map_err(|_| anyhow!("no extension results"))?;
    let res = results.call0(&cred).map_err(js_err)?;
    let out = get(&get(&get(&res, "prf"), "results"), "first");
    if out.is_undefined() || out.is_null() {
        return Err(anyhow!("this browser didn't get a secret from the key (no PRF support); try Chrome, Edge or Firefox"));
    }
    Ok(Uint8Array::new(&out).to_vec())
}

fn getrandom(buf: &mut [u8]) {
    if let Some(c) = web_sys::window().and_then(|w| w.crypto().ok()) {
        let _ = c.get_random_values_with_u8_array(buf);
    }
}

/// The remote browser hosts enrolled with the key.
pub async fn hosts(id: &hp2p::KeyIdentity) -> Result<Vec<hp2p::KeyDevice>> {
    let opts = hp2p::Options::new(id.worker.clone());
    Ok(hp2p::key::devices(&opts, id).await?.into_iter().filter(|d| d.app.as_deref() == Some(APP)).collect())
}
