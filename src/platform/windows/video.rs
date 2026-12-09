use std::{
    ffi::c_void,
    io,
    mem::ManuallyDrop,
    ptr,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HMODULE, HWND, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN},
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        Media::MediaFoundation::*,
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            Variant::VARIANT,
        },
    },
    core::{Error, GUID, Interface},
};

struct MediaFoundation;

impl MediaFoundation {
    fn start() -> windows::core::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            unsafe { CoUninitialize() };
            return Err(error);
        }
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

fn hardware_transforms(
    adapter: &IDXGIAdapter1,
    category: GUID,
    input: GUID,
    output: GUID,
) -> windows::core::Result<Vec<IMFActivate>> {
    let descriptor = unsafe { adapter.GetDesc1()? };
    // MFT_ENUM_ADAPTER_LUID expects the native LUID as a blob (LowPart, HighPart).
    let mut luid = [0; 8];
    luid[..4].copy_from_slice(&descriptor.AdapterLuid.LowPart.to_ne_bytes());
    luid[4..].copy_from_slice(&descriptor.AdapterLuid.HighPart.to_ne_bytes());
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, 1)? };
    let attributes = attributes.expect("MFCreateAttributes returned no attributes");
    unsafe { attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid)? };
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: input,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output,
    };
    let mut activations = ptr::null_mut();
    let mut count = 0;
    unsafe {
        MFTEnum2(
            category,
            MFT_ENUM_FLAG_HARDWARE,
            Some(&input),
            Some(&output),
            &attributes,
            &mut activations,
            &mut count,
        )?;
        let transforms = if count == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts_mut(activations, count as usize)
                .iter_mut()
                .filter_map(Option::take)
                .collect()
        };
        CoTaskMemFree(Some(activations.cast::<c_void>()));
        Ok(transforms)
    }
}

/// Reports registered H.264 transforms per adapter. A streaming test is still needed to
/// establish whether a transform accepts the D3D11 surfaces and selected frame size.
pub fn probe() -> io::Result<()> {
    let _media = MediaFoundation::start().map_err(io::Error::other)?;
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(io::Error::other)?;
    for index in 0.. {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(io::Error::other(error)),
        };
        let descriptor = unsafe { adapter.GetDesc1() }.map_err(io::Error::other)?;
        let description = &descriptor.Description;
        let length = description
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(description.len());
        let name = String::from_utf16_lossy(&description[..length]);
        let encoders = hardware_transforms(
            &adapter,
            MFT_CATEGORY_VIDEO_ENCODER,
            MFVideoFormat_NV12,
            MFVideoFormat_H264,
        );
        let decoders = hardware_transforms(
            &adapter,
            MFT_CATEGORY_VIDEO_DECODER,
            MFVideoFormat_H264,
            MFVideoFormat_NV12,
        );
        println!("{name}");
        for (role, result) in [("encoder", encoders), ("decoder", decoders)] {
            match result {
                Ok(registered) => println!(
                    "  H.264 {role} hardware registrations: {}",
                    registered.len()
                ),
                Err(error) => println!("  H.264 {role} enumeration failed: {error}"),
            }
        }
        match codec_self_test(&adapter) {
            Ok((bytes, decoded)) => {
                println!("  D3D11 NV12 → H.264 (1920 × 1080): {bytes} bytes");
                match decoded {
                    Ok(()) => println!("  H.264 → D3D11 NV12 (1920 × 1080): OK"),
                    Err(error) => println!("  H.264 → D3D11 NV12 test failed: {error}"),
                }
            }
            Err(error) => println!("  D3D11 NV12 → H.264 test failed: {error}"),
        }
    }
    Ok(())
}

const FPS: u32 = 30;
const FRAME_DURATION: i64 = 10_000_000 / FPS as i64;

pub(crate) struct VideoProcessor {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl VideoProcessor {
    pub(crate) fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
        rgb_input: bool,
    ) -> windows::core::Result<Self> {
        let device: ID3D11VideoDevice = device.cast()?;
        let context: ID3D11VideoContext = context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: FPS,
            Denominator: 1,
        };
        let description = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let enumerator = device.CreateVideoProcessorEnumerator(&description)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let colors: ID3D11VideoContext1 = context.cast()?;
            let rgb = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
            let yuv = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;
            colors.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                if rgb_input { rgb } else { yuv },
            );
            colors
                .VideoProcessorSetOutputColorSpace1(&processor, if rgb_input { yuv } else { rgb });
            Ok(Self {
                device,
                context,
                enumerator,
                processor,
            })
        }
    }

    pub(crate) fn convert(
        &self,
        source: &ID3D11Texture2D,
        slice: u32,
        target: &ID3D11Texture2D,
        area: Option<(RECT, RECT)>,
    ) -> windows::core::Result<()> {
        let mut input = None;
        let mut output = None;
        let input_description = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
            ..Default::default()
        };
        let output_description = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        unsafe {
            self.device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_description,
                Some(&mut input),
            )?;
            self.device.CreateVideoProcessorOutputView(
                target,
                &self.enumerator,
                &output_description,
                Some(&mut output),
            )?;
            let output = output.expect("D3D11 returned no video processor output view");
            if let Some((source, destination)) = area {
                self.context.VideoProcessorSetStreamSourceRect(
                    &self.processor,
                    0,
                    true,
                    Some(&source),
                );
                self.context.VideoProcessorSetStreamDestRect(
                    &self.processor,
                    0,
                    true,
                    Some(&destination),
                );
            }
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                &output,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result
        }
    }
}

pub(crate) fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind: u32,
    initial: Option<&D3D11_SUBRESOURCE_DATA>,
) -> windows::core::Result<ID3D11Texture2D> {
    let mut texture = None;
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        ..Default::default()
    };
    unsafe {
        device.CreateTexture2D(&description, initial.map(ptr::from_ref), Some(&mut texture))?
    };
    Ok(texture.expect("D3D11 returned no texture"))
}

fn media_type(subtype: GUID, width: u32, height: u32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let format = MFCreateMediaType()?;
        format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        format.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        format.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        format.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1)?;
        format.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1_u64 << 32) | 1)?;
        format.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(format)
    }
}

fn device_manager(device: &ID3D11Device) -> windows::core::Result<IMFDXGIDeviceManager> {
    let mut manager = None;
    let mut token = 0;
    unsafe {
        let _ = device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.expect("MFCreateDXGIDeviceManager returned no manager");
        manager.ResetDevice(device, token)?;
        Ok(manager)
    }
}

struct HardwareEncoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    activation: IMFActivate,
    _manager: IMFDXGIDeviceManager,
    input_id: u32,
    output_id: u32,
    timestamp: i64,
    input_tokens: u32,
}

impl HardwareEncoder {
    fn open(
        adapter: &IDXGIAdapter1,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        bitrate: u32,
    ) -> windows::core::Result<Self> {
        let manager = device_manager(device)?;
        let activations = hardware_transforms(
            adapter,
            MFT_CATEGORY_VIDEO_ENCODER,
            MFVideoFormat_NV12,
            MFVideoFormat_H264,
        )?;
        let mut failure = Error::new(
            MF_E_TOPO_CODEC_NOT_FOUND,
            "no hardware H.264 encoder on the capture adapter",
        );
        for activation in activations {
            match Self::configure(&activation, &manager, width, height, bitrate) {
                Ok(encoder) => return Ok(encoder),
                Err(error) => {
                    let _ = unsafe { activation.ShutdownObject() };
                    failure = error;
                }
            }
        }
        Err(failure)
    }

    fn configure(
        activation: &IMFActivate,
        manager: &IMFDXGIDeviceManager,
        width: u32,
        height: u32,
        bitrate: u32,
    ) -> windows::core::Result<Self> {
        unsafe {
            let transform: IMFTransform = activation.ActivateObject()?;
            let attributes = transform.GetAttributes()?;
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            if let Ok(codec) = transform.cast::<ICodecAPI>() {
                let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = codec.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                let _ = codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate));
                let _ = codec.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(bitrate));
            }
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            let (mut input_id, mut output_id) = ([0], [0]);
            match transform.GetStreamIDs(&mut input_id, &mut output_id) {
                Ok(()) => (),
                Err(error) if error.code() == windows::Win32::Foundation::E_NOTIMPL => (),
                Err(error) => return Err(error),
            }
            let [input_id] = input_id;
            let [output_id] = output_id;
            let output = media_type(MFVideoFormat_H264, width, height)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
            transform.SetOutputType(output_id, &output, 0)?;
            transform.SetInputType(input_id, &media_type(MFVideoFormat_NV12, width, height)?, 0)?;
            let events = transform.cast()?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                events,
                activation: activation.clone(),
                _manager: manager.clone(),
                input_id,
                output_id,
                timestamp: 0,
                input_tokens: 0,
            })
        }
    }

    fn encode(&mut self, texture: &ID3D11Texture2D) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_millis(500);
        if self.input_tokens == 0 {
            self.wait_for(METransformNeedInput, deadline)?;
        }
        self.input_tokens -= 1;
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
                .map_err(io::Error::other)?;
            let sample = MFCreateSample().map_err(io::Error::other)?;
            sample.AddBuffer(&buffer).map_err(io::Error::other)?;
            sample
                .SetSampleTime(self.timestamp)
                .map_err(io::Error::other)?;
            sample
                .SetSampleDuration(FRAME_DURATION)
                .map_err(io::Error::other)?;
            self.transform
                .ProcessInput(self.input_id, &sample, 0)
                .map_err(io::Error::other)?;
        }
        self.timestamp += FRAME_DURATION;
        self.wait_for(METransformHaveOutput, deadline)?;
        let sample = self.output(deadline)?;
        unsafe {
            let buffer = sample
                .ConvertToContiguousBuffer()
                .map_err(io::Error::other)?;
            let mut bytes = ptr::null_mut();
            let mut length = 0;
            buffer
                .Lock(&mut bytes, None, Some(&mut length))
                .map_err(io::Error::other)?;
            let data = if length == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(bytes, length as usize).to_vec()
            };
            buffer.Unlock().map_err(io::Error::other)?;
            Ok(data)
        }
    }

    fn output(&mut self, deadline: Instant) -> io::Result<IMFSample> {
        for _ in 0..3 {
            match output_sample(&self.transform, self.output_id) {
                Ok(Some(sample)) => return Ok(sample),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    unsafe {
                        let format = self
                            .transform
                            .GetOutputAvailableType(self.output_id, 0)
                            .map_err(|error| {
                                io::Error::other(format!("H.264 output type query: {error}"))
                            })?;
                        self.transform
                            .SetOutputType(self.output_id, &format, 0)
                            .map_err(|error| {
                                io::Error::other(format!("H.264 output type change: {error}"))
                            })?;
                    }
                    self.wait_for(METransformHaveOutput, deadline)?;
                }
                Err(error) => return Err(io::Error::other(error)),
                Ok(None) => break,
            }
        }
        Err(io::Error::other("H.264 encoder produced no sample"))
    }

    fn wait_for(&mut self, wanted: MF_EVENT_TYPE, deadline: Instant) -> io::Result<()> {
        while Instant::now() < deadline {
            match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => unsafe {
                    event
                        .GetStatus()
                        .and_then(|status| status.ok())
                        .map_err(io::Error::other)?;
                    let kind = event.GetType().map_err(io::Error::other)?;
                    if kind == METransformNeedInput.0 as u32 {
                        self.input_tokens += 1;
                    }
                    if kind == wanted.0 as u32 {
                        return Ok(());
                    }
                },
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("H.264 encoder event {} timed out", wanted.0),
        ))
    }
}

struct HardwareDecoder {
    transform: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    timestamp: i64,
}

impl HardwareDecoder {
    fn open(device: &ID3D11Device, width: u32, height: u32) -> windows::core::Result<Self> {
        let manager = device_manager(device)?;
        unsafe {
            // The Windows H.264 decoder uses DXVA when it receives a D3D11 device manager.
            // decode() checks for an actual NV12 DXGI surface before accepting the result.
            let transform: IMFTransform =
                CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let attributes = transform.GetAttributes()?;
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            transform.SetInputType(0, &media_type(MFVideoFormat_H264, width, height)?, 0)?;
            transform.SetOutputType(0, &media_type(MFVideoFormat_NV12, width, height)?, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                _manager: manager,
                timestamp: 0,
            })
        }
    }

    fn decode(&mut self, bytes: &[u8]) -> windows::core::Result<Option<IMFSample>> {
        unsafe {
            let length = u32::try_from(bytes.len()).map_err(|_| {
                Error::new(
                    windows::Win32::Foundation::E_INVALIDARG,
                    "H.264 sample too large",
                )
            })?;
            let buffer = MFCreateMemoryBuffer(length)?;
            let mut data = ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.timestamp)?;
            sample.SetSampleDuration(FRAME_DURATION)?;
            self.transform.ProcessInput(0, &sample, 0)?;
            self.timestamp += FRAME_DURATION;
            loop {
                match output_sample(&self.transform, 0) {
                    Ok(Some(sample)) => {
                        sample.GetBufferByIndex(0)?.cast::<IMFDXGIBuffer>()?;
                        return Ok(Some(sample));
                    }
                    Ok(None) => return Ok(None),
                    Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        return Ok(None);
                    }
                    Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let format = self.transform.GetOutputAvailableType(0, 0)?;
                        if format.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                            return Err(error);
                        }
                        self.transform.SetOutputType(0, &format, 0)?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
}

impl Drop for HardwareEncoder {
    fn drop(&mut self) {
        let _ = unsafe { self.activation.ShutdownObject() };
    }
}

fn output_sample(transform: &IMFTransform, id: u32) -> windows::core::Result<Option<IMFSample>> {
    unsafe {
        let info = transform.GetOutputStreamInfo(id)?;
        let provides =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let sample = if info.dwFlags & provides == 0 {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
            Some(sample)
        } else {
            None
        };
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: id,
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        }];
        let result = transform.ProcessOutput(0, &mut output, &mut 0);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        ManuallyDrop::drop(&mut output[0].pEvents);
        result.map(|()| sample)
    }
}

/// Checks the GPU color conversion and codec round-trip with a 1080p synthetic frame.
fn codec_self_test(adapter: &IDXGIAdapter1) -> io::Result<(usize, io::Result<()>)> {
    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(io::Error::other)?;
    let device = device.ok_or_else(|| io::Error::other("missing D3D11 device"))?;
    let context = context.ok_or_else(|| io::Error::other("missing D3D11 context"))?;
    let mut encoder = HardwareEncoder::open(adapter, &device, WIDTH, HEIGHT, 4_000_000)
        .map_err(io::Error::other)?;
    let dimensions = (WIDTH, HEIGHT);
    let pixels = vec![0xff40_80c0_u32; (WIDTH * HEIGHT) as usize];
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: WIDTH * 4,
        SysMemSlicePitch: 0,
    };
    let rgb = create_texture(
        &device,
        WIDTH,
        HEIGHT,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        0,
        Some(&initial),
    )
    .map_err(io::Error::other)?;
    let texture = create_texture(
        &device,
        WIDTH,
        HEIGHT,
        DXGI_FORMAT_NV12,
        D3D11_BIND_RENDER_TARGET.0 as u32,
        None,
    )
    .map_err(io::Error::other)?;
    VideoProcessor::new(&device, &context, dimensions, dimensions, true)
        .and_then(|converter| converter.convert(&rgb, 0, &texture, None))
        .map_err(io::Error::other)?;
    let frame = encoder.encode(&texture)?;
    if frame.is_empty() {
        return Err(io::Error::other("H.264 encoder produced an empty frame"));
    }
    let decoded = (|| {
        let mut decoder =
            HardwareDecoder::open(&device, WIDTH, HEIGHT).map_err(io::Error::other)?;
        let mut image = decoder.decode(&frame).map_err(io::Error::other)?;
        for _ in 0..3 {
            if image.is_some() {
                break;
            }
            image = decoder
                .decode(&encoder.encode(&texture)?)
                .map_err(io::Error::other)?;
        }
        image.ok_or_else(|| io::Error::other("H.264 decoder did not return a frame"))?;
        Ok(())
    })();
    Ok((frame.len(), decoded))
}

pub(crate) struct ScreenEncoder {
    encoder: HardwareEncoder,
    converter: VideoProcessor,
    device: ID3D11Device,
    size: (u32, u32),
    _media: MediaFoundation,
}

#[derive(Clone)]
pub struct CaptureFrame {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) bitrate: u32,
}

#[derive(Clone)]
pub struct GpuFrame {
    texture: ID3D11Texture2D,
    size: (u32, u32),
}

pub struct ScreenDecoder {
    decoder: Option<HardwareDecoder>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    size: (u32, u32),
    _media: MediaFoundation,
}

impl ScreenDecoder {
    pub fn open() -> io::Result<Self> {
        let media = MediaFoundation::start().map_err(io::Error::other)?;
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(io::Error::other)?;
        let device = device.ok_or_else(|| io::Error::other("missing D3D11 device"))?;
        let context = context.ok_or_else(|| io::Error::other("missing D3D11 context"))?;
        Ok(Self {
            decoder: None,
            device,
            context,
            size: (0, 0),
            _media: media,
        })
    }

    pub fn decode(
        &mut self,
        width: u16,
        height: u16,
        reset: bool,
        bytes: &[u8],
    ) -> io::Result<Option<GpuFrame>> {
        let size = (u32::from(width), u32::from(height));
        if reset || self.size != size || self.decoder.is_none() {
            self.decoder = Some(
                HardwareDecoder::open(&self.device, size.0, size.1).map_err(io::Error::other)?,
            );
            self.size = size;
        }
        if bytes.is_empty() {
            return Ok(None);
        }
        let Some(sample) = self
            .decoder
            .as_mut()
            .unwrap()
            .decode(bytes)
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        unsafe {
            let buffer: IMFDXGIBuffer = sample
                .GetBufferByIndex(0)
                .and_then(|buffer| buffer.cast())
                .map_err(io::Error::other)?;
            let mut source = None::<ID3D11Texture2D>;
            buffer
                .GetResource(
                    &ID3D11Texture2D::IID,
                    (&mut source as *mut Option<ID3D11Texture2D>).cast(),
                )
                .map_err(io::Error::other)?;
            let source = source.ok_or_else(|| io::Error::other("missing H.264 output texture"))?;
            let slice = buffer.GetSubresourceIndex().map_err(io::Error::other)?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            source.GetDesc(&mut desc);
            if desc.Format != DXGI_FORMAT_NV12 || desc.Width < size.0 || desc.Height < size.1 {
                return Err(io::Error::other(
                    "unexpected H.264 output surface format or dimensions",
                ));
            }
            let texture = create_texture(&self.device, size.0, size.1, DXGI_FORMAT_NV12, 0, None)
                .map_err(io::Error::other)?;
            let area = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: size.0,
                bottom: size.1,
                back: 1,
            };
            self.context
                .CopySubresourceRegion(&texture, 0, 0, 0, 0, &source, slice, Some(&area));
            Ok(Some(GpuFrame { texture, size }))
        }
    }
}

pub struct Presenter {
    swap_chain: IDXGISwapChain1,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    processor: Option<VideoProcessor>,
    source_size: (u32, u32),
    target_size: (u32, u32),
}

impl Presenter {
    pub fn new(hwnd: HWND, frame: &GpuFrame, width: u32, height: u32) -> io::Result<Self> {
        (|| unsafe {
            let device = frame.texture.GetDevice()?;
            let context = device.GetImmediateContext()?;
            let dxgi: IDXGIDevice = device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let description = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap_chain =
                factory.CreateSwapChainForHwnd(&device, hwnd, &description, None, None)?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            Ok(Self {
                swap_chain,
                device,
                context,
                processor: None,
                source_size: (0, 0),
                target_size: (width, height),
            })
        })()
        .map_err(|error: Error| io::Error::other(error))
    }

    pub fn draw(
        &mut self,
        frame: &GpuFrame,
        target: (u32, u32),
        source: RECT,
        destination: RECT,
    ) -> io::Result<()> {
        (|| unsafe {
            if self.target_size != target {
                self.context.Flush();
                self.swap_chain.ResizeBuffers(
                    0,
                    target.0,
                    target.1,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                self.target_size = target;
                self.processor = None;
            }
            if self.processor.is_none() || self.source_size != frame.size {
                self.processor = Some(VideoProcessor::new(
                    &self.device,
                    &self.context,
                    frame.size,
                    target,
                    false,
                )?);
                self.source_size = frame.size;
            }
            let back_buffer = self.swap_chain.GetBuffer::<ID3D11Texture2D>(0)?;
            self.processor.as_ref().unwrap().convert(
                &frame.texture,
                0,
                &back_buffer,
                Some((source, destination)),
            )?;
            self.swap_chain.Present(0, DXGI_PRESENT(0)).ok()
        })()
        .map_err(io::Error::other)
    }
}

impl ScreenEncoder {
    pub(crate) fn matches(&self, source: &ID3D11Texture2D) -> bool {
        unsafe { source.GetDevice() }.is_ok_and(|device| device == self.device)
    }
    pub(crate) fn open(
        source: &ID3D11Texture2D,
        width: u16,
        height: u16,
        bitrate: u32,
    ) -> io::Result<Self> {
        let media = MediaFoundation::start().map_err(io::Error::other)?;
        let size = (u32::from(width), u32::from(height));
        let device = unsafe { source.GetDevice() }.map_err(io::Error::other)?;
        let dxgi: IDXGIDevice = device.cast().map_err(io::Error::other)?;
        let adapter: IDXGIAdapter1 =
            unsafe { dxgi.GetAdapter().and_then(|adapter| adapter.cast()) }
                .map_err(io::Error::other)?;
        let context = unsafe { device.GetImmediateContext() }.map_err(io::Error::other)?;
        let converter =
            VideoProcessor::new(&device, &context, size, size, true).map_err(io::Error::other)?;
        let encoder = HardwareEncoder::open(&adapter, &device, size.0, size.1, bitrate)
            .map_err(io::Error::other)?;
        Ok(Self {
            encoder,
            converter,
            device,
            size,
            _media: media,
        })
    }

    pub(crate) fn encode(&mut self, source: &ID3D11Texture2D) -> io::Result<Vec<u8>> {
        // The MFT may keep input buffers alive after ProcessOutput. Give each frame an
        // independent output texture so that a later conversion cannot overwrite it.
        let target = create_texture(
            &self.device,
            self.size.0,
            self.size.1,
            DXGI_FORMAT_NV12,
            D3D11_BIND_RENDER_TARGET.0 as u32,
            None,
        )
        .map_err(io::Error::other)?;
        self.converter
            .convert(source, 0, &target, None)
            .map_err(io::Error::other)?;
        self.encoder.encode(&target)
    }
}
