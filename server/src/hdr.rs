//! HDR displays: Windows hands captured frames over in a wide brightness range. Shown as-is on a normal
//! (SDR) screen they look far too bright, so they are converted on the graphics card before encoding.

use std::ffi::c_void;
use windows::core::{s, PCSTR};
use windows::Win32::Devices::Display::*;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::*;

/// If a connected display has HDR switched on, returns its "SDR content brightness" in nits.
pub fn sdr_white_nits() -> Option<f32> {
    unsafe {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count).0 != 0 {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut path_count, paths.as_mut_ptr(), &mut mode_count, modes.as_mut_ptr(), None).0 != 0 {
            return None;
        }
        for path in paths.iter().take(path_count as usize) {
            let mut color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
            color.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
            color.header.size = std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
            color.header.adapterId = path.targetInfo.adapterId;
            color.header.id = path.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut color.header) != 0 || color.Anonymous.value & 0x2 == 0 {
                continue; // bit 1 = HDR ("advanced colour") is enabled
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            white.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
            white.header.size = std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
            white.header.adapterId = path.targetInfo.adapterId;
            white.header.id = path.targetInfo.id;
            let nits = if DisplayConfigGetDeviceInfo(&mut white.header) == 0 && white.SDRWhiteLevel > 0 { white.SDRWhiteLevel as f32 / 1000.0 * 80.0 } else { 240.0 };
            return Some(nits);
        }
        None
    }
}

const SHADER: &str = r#"
Texture2D<float4> src : register(t0);
SamplerState smp : register(s0);
// mode: 0 = HDR display to a normal picture, 1 = HDR display to true HDR, 2 = normal display (only resized).
cbuffer Params : register(b0) { float scale; float mode; float2 inv_size; float spread; float3 unused; };

float4 vs(uint id : SV_VertexID) : SV_Position {
    return float4((id == 1) ? 3.0 : -1.0, (id == 2) ? -3.0 : 1.0, 0.0, 1.0);   // one triangle covering the screen
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    // Four samples spread inside the output pixel: a clean picture when it is being made smaller (spread is 0 at full size).
    float2 uv = pos.xy * inv_size, q = inv_size * spread;
    float3 lin = (src.SampleLevel(smp, uv + float2(-q.x, -q.y), 0).rgb + src.SampleLevel(smp, uv + float2(q.x, -q.y), 0).rgb
                + src.SampleLevel(smp, uv + float2(-q.x, q.y), 0).rgb + src.SampleLevel(smp, uv + float2(q.x, q.y), 0).rgb) * 0.25;
    if (mode > 1.5) return float4(lin, 1.0);
    // From here: linear light, 1.0 = 80 nits, BT.709 primaries.
    if (mode > 0.5) {
        // True HDR: keep the full range. Convert to BT.2020 primaries and the PQ curve (HDR10).
        float3 wide = float3(dot(lin, float3(0.6274, 0.3293, 0.0433)), dot(lin, float3(0.0691, 0.9195, 0.0114)), dot(lin, float3(0.0164, 0.0880, 0.8956)));
        float3 y = pow(saturate(max(wide, 0.0) * (80.0 / 10000.0)), 0.1593017578125);
        return float4(pow((0.8359375 + 18.8515625 * y) / (1.0 + 18.6875 * y), 78.84375), 1.0);
    }
    // Normal screens: bring "SDR white" to 1.0.
    float3 c = max(lin * scale, 0.0);
    // Highlights brighter than SDR white are eased down smoothly instead of clipping to flat white.
    float peak = max(c.r, max(c.g, c.b));
    if (peak > 0.8) c *= (0.8 + 0.2 * (1.0 - exp(-(peak - 0.8) / 0.2))) / peak;
    c = saturate(c);
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(c, 1.0 / 2.4) - 0.055;
    return float4(lerp(lo, hi, step(0.0031308, c)), 1.0);   // standard sRGB encoding
}
"#;

/// Draws a captured frame into the encoder texture: brightness corrected on an HDR display, and resized if asked.
pub struct Converter {
    sampler: ID3D11SamplerState,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    params: ID3D11Buffer,
    target: ID3D11RenderTargetView,
    viewport: D3D11_VIEWPORT,
}

unsafe fn compile(entry: PCSTR, profile: PCSTR) -> Result<ID3DBlob, String> {
    let mut code = None;
    let mut errors = None;
    let r = D3DCompile(SHADER.as_ptr() as *const c_void, SHADER.len(), PCSTR::null(), None, None, entry, profile, 0, 0, &mut code, Some(&mut errors));
    if let Err(e) = r {
        let detail = errors.map(|b: ID3DBlob| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).into_owned()).unwrap_or_default();
        return Err(format!("shader: {e} {detail}"));
    }
    code.ok_or_else(|| "shader: no output".to_string())
}

impl Converter {
    /// `width` x `height` is the size of `target`. `sdr_white_nits` is None when the display is not in HDR mode.
    pub fn new(device: &ID3D11Device, target: &ID3D11Texture2D, width: u32, height: u32, sdr_white_nits: Option<f32>, hdr_out: bool, resized: bool) -> Result<Self, String> {
        unsafe {
            let e = |x: windows::core::Error| format!("HDR converter: {x}");
            let vs_code = compile(s!("vs"), s!("vs_5_0"))?;
            let ps_code = compile(s!("ps"), s!("ps_5_0"))?;
            let bytes = |b: &ID3DBlob| std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
            let (mut vs, mut ps, mut rtv, mut buffer) = (None, None, None, None);
            device.CreateVertexShader(bytes(&vs_code), None, Some(&mut vs)).map_err(e)?;
            device.CreatePixelShader(bytes(&ps_code), None, Some(&mut ps)).map_err(e)?;
            device.CreateRenderTargetView(target, None, Some(&mut rtv)).map_err(e)?;

            let mode = match (sdr_white_nits, hdr_out) { (None, _) => 2.0, (Some(_), true) => 1.0, (Some(_), false) => 0.0 };
            let params = [80.0 / sdr_white_nits.unwrap_or(80.0), mode, 1.0 / width as f32, 1.0 / height as f32, if resized { 0.25 } else { 0.0 }, 0.0, 0.0, 0.0f32];
            let mut sampler = None;
            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler)).map_err(e)?;
            let desc = D3D11_BUFFER_DESC { ByteWidth: 32, Usage: D3D11_USAGE_IMMUTABLE, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
            let init = D3D11_SUBRESOURCE_DATA { pSysMem: params.as_ptr() as *const c_void, ..Default::default() };
            device.CreateBuffer(&desc, Some(&init), Some(&mut buffer)).map_err(e)?;

            Ok(Converter {
                sampler: sampler.unwrap(),
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                params: buffer.unwrap(),
                target: rtv.unwrap(),
                viewport: D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: width as f32, Height: height as f32, MinDepth: 0.0, MaxDepth: 1.0 },
            })
        }
    }

    pub fn convert(&self, device: &ID3D11Device, context: &ID3D11DeviceContext, frame: &ID3D11Texture2D) -> Result<(), String> {
        unsafe {
            let mut view = None;
            device.CreateShaderResourceView(frame, None, Some(&mut view)).map_err(|x| format!("HDR frame: {x}"))?;
            context.OMSetRenderTargets(Some(&[Some(self.target.clone())]), None);
            context.RSSetViewports(Some(&[self.viewport]));
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.PSSetShaderResources(0, Some(&[view]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
            Ok(())
        }
    }
}
