//! Exact typed native identities crossing only the authenticated manager wire.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use wlr_platform::{
    PhysicalSize, SurfaceSize, VisualBinding, VisualWithdrawalReceipt, VisualWithdrawalRequest,
};

pub(crate) fn binding_value(binding: VisualBinding) -> Value {
    json!({"connection":binding.connection_generation,"surface":binding.surface_generation,
        "geometry":binding.geometry_revision,"physical":[binding.size.physical.width,binding.size.physical.height],
        "logical":binding.size.css_size,"scale120":binding.size.scale120})
}

pub(crate) fn binding(value: &Value) -> Result<VisualBinding> {
    let number = |name: &str| -> Result<u64> {
        let value = value[name]
            .as_u64()
            .context("invalid native visual identity")?;
        ensure!(value != 0, "zero native visual identity");
        Ok(value)
    };
    let extent = |name: &str| -> Result<[u32; 2]> {
        let array = value[name]
            .as_array()
            .context("invalid native visual extent")?;
        ensure!(array.len() == 2, "invalid native visual extent length");
        let mut result = [0; 2];
        for (index, item) in array.iter().enumerate() {
            result[index] =
                u32::try_from(item.as_u64().context("invalid native visual dimension")?)?;
            ensure!(
                (1..=16_384).contains(&result[index]),
                "native visual extent out of bounds"
            );
        }
        Ok(result)
    };
    let [width, height] = extent("physical")?;
    let scale120 = u32::try_from(number("scale120")?)?;
    ensure!(scale120 <= 960, "native visual scale out of bounds");
    Ok(VisualBinding {
        connection_generation: number("connection")?,
        surface_generation: number("surface")?,
        geometry_revision: number("geometry")?,
        size: SurfaceSize {
            physical: PhysicalSize { width, height },
            css_size: extent("logical")?,
            scale120,
        },
    })
}

pub(crate) fn request_value(request: VisualWithdrawalRequest) -> Value {
    json!({"nonce":request.sequence,"expected":binding_value(request.expected)})
}

pub(crate) fn request(value: &Value) -> Result<VisualWithdrawalRequest> {
    let sequence = value["nonce"]
        .as_u64()
        .context("invalid visual withdrawal nonce")?;
    ensure!(sequence != 0, "zero visual withdrawal nonce");
    Ok(VisualWithdrawalRequest {
        sequence,
        expected: binding(&value["expected"])?,
    })
}

pub(crate) fn receipt_value(receipt: VisualWithdrawalReceipt) -> Value {
    json!({"request":request_value(receipt.request),"binding":binding_value(receipt.binding)})
}

pub(crate) fn receipt(value: &Value) -> Result<VisualWithdrawalReceipt> {
    let request = request(&value["request"])?;
    let binding = binding(&value["binding"])?;
    ensure!(
        request.expected == binding,
        "withdrawal actual/expected binding mismatch"
    );
    Ok(VisualWithdrawalReceipt { request, binding })
}

#[derive(Default)]
pub(crate) struct State {
    pub binding: Option<VisualBinding>,
    pub supported: bool,
    pub request: Option<VisualWithdrawalRequest>,
    pub delivered: bool,
    pub fenced: bool,
}

impl State {
    pub fn accept(&mut self, request: VisualWithdrawalRequest) -> Result<()> {
        ensure!(
            self.supported
                && self.binding == Some(request.expected)
                && self.request.is_none()
                && !self.fenced,
            "stale/unsupported native withdrawal request"
        );
        self.request = Some(request);
        Ok(())
    }
    pub fn take(&mut self) -> Option<VisualWithdrawalRequest> {
        if self.delivered {
            return None;
        }
        let request = self.request?;
        self.delivered = true;
        Some(request)
    }
    pub fn fence(&mut self, request: VisualWithdrawalRequest) -> Result<()> {
        ensure!(
            self.request == Some(request)
                && self.binding == Some(request.expected)
                && self.delivered
                && !self.fenced,
            "stale visual presenter fence"
        );
        self.fenced = true;
        Ok(())
    }
    pub fn withdrawn(&self, receipt: VisualWithdrawalReceipt) -> Result<()> {
        ensure!(
            self.fenced
                && self.request == Some(receipt.request)
                && self.binding == Some(receipt.binding)
                && receipt.binding == receipt.request.expected,
            "stale native withdrawal receipt"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/managed_audio/visual.rs"]
mod tests;
