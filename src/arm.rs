use crate::error::Error;
use crate::error::Error::{DisplayLocationNotFound, ServiceNotFound};
use crate::iokit::IoIterator;
use crate::iokit::{CoreDisplay_DisplayCreateInfoDictionary, IoObject};
use crate::{kern_try, verify_io};
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use core_foundation_sys::base::{kCFAllocatorDefault, CFAllocatorRef, CFTypeRef, OSStatus};
use core_graphics::display::CGDisplay;
use ddc::{I2C_ADDRESS_DDC_CI, SUB_ADDRESS_DDC_CI};
use io_kit_sys::keys::kIOServicePlane;
use io_kit_sys::types::{io_object_t, io_registry_entry_t};
use io_kit_sys::{
    kIORegistryIterateRecursively, IORegistryEntryCreateCFProperty, IORegistryEntryGetName,
    IORegistryEntryGetParentEntry, IORegistryEntryGetPath,
};
use mach2::kern_return::KERN_SUCCESS;
use std::ffi::CStr;
use std::os::raw::{c_uint, c_void};
use std::time::Duration;

pub type IOAVService = CFTypeRef;

/// Sends a DDC/CI packet and optionally reads the reply.
///
/// `request_data` is the full packet starting with the source address (0x51).
/// `sub_address_in_payload` selects how that first byte reaches the bus, see [`sub_address_in_payload`].
pub(crate) fn execute<'a>(
    service: &IOAVService,
    i2c_address: u16,
    request_data: &[u8],
    out: &'a mut [u8],
    response_delay: Duration,
    sub_address_in_payload: bool,
) -> Result<&'a mut [u8], crate::error::Error> {
    // By default the source address is passed as `dataAddress` and stripped from the payload.
    let payload = if sub_address_in_payload {
        request_data
    } else {
        &request_data[1..]
    };
    unsafe {
        verify_io(IOAVServiceWriteI2C(
            *service,
            i2c_address as _, // I2C_ADDRESS_DDC_CI as u32,
            SUB_ADDRESS_DDC_CI as _,
            payload.as_ptr() as _,
            payload.len() as _,
        ))?;
    };
    if !out.is_empty() {
        std::thread::sleep(response_delay);
        unsafe {
            verify_io(IOAVServiceReadI2C(
                *service,
                i2c_address as _, // I2C_ADDRESS_DDC_CI as u32,
                0,
                out.as_mut_ptr() as _,
                out.len() as u32,
            ))?;
        };
        Ok(out)
    } else {
        Ok(&mut [0u8; 0])
    }
}

/// Detects whether the DDC/CI source address (0x51) has to be sent as the first payload byte.
///
/// On some systems (observed on an M4 Pro with macOS 26) `IOAVServiceWriteI2C` does not put its
/// `dataAddress` argument on the wire. The display then receives a packet without the source address
/// and answers with a null message (`6E 80 BE`) or not at all, so every DDC/CI command fails.
/// Older systems do send `dataAddress`, and adding 0x51 to the payload there would duplicate it.
///
/// `probe` must be an encoded "Get VCP Feature" request: it changes nothing on the display. The
/// default framing is tried first, so systems where it already works keep the previous behaviour.
pub(crate) fn sub_address_in_payload(
    service: &IOAVService,
    i2c_address: u16,
    probe: &[u8],
    response_delay: Duration,
) -> bool {
    for inline in [false, true] {
        let mut reply = [0u8; 11];
        if execute(service, i2c_address, probe, &mut reply, response_delay, inline).is_ok() && is_vcp_reply(&reply) {
            return inline;
        }
    }
    false
}

/// Whether `reply` starts like a "Get VCP Feature Reply" (source 0x6E, length 8, opcode 0x02).
fn is_vcp_reply(reply: &[u8]) -> bool {
    reply.len() >= 3 && reply[0] == 0x6E && reply[1] == 0x88 && reply[2] == 0x02
}

/// Returns an AVService and its DDC I2C address for a given display
pub(crate) fn get_display_av_service(display: CGDisplay) -> Result<(IOAVService, u16), Error> {
    if display.is_builtin() {
        return Err(ServiceNotFound);
    }
    let display_infos: CFDictionary<CFString, CFType> =
        unsafe { CFDictionary::wrap_under_create_rule(CoreDisplay_DisplayCreateInfoDictionary(display.id)) };
    let location = display_infos
        .find(CFString::from_static_string("IODisplayLocation"))
        .ok_or(DisplayLocationNotFound)?
        .downcast::<CFString>()
        .ok_or(DisplayLocationNotFound)?
        .to_string();

    let mut found_display = false;
    for service in IoIterator::root()? {
        if !found_display {
            // The display's framebuffer is the node at its IODisplayLocation, whatever its name.
            if let Ok(registry_location) = get_service_registry_entry_path((&service).into()) {
                found_display = registry_location == location;
            }
            continue;
        }
        match get_service_registry_entry_name((&service).into())?.as_str() {
            // Another display's framebuffer: this display has no AV service.
            "AppleCLCD2" | "IOMobileFramebufferShim" => return Err(ServiceNotFound),
            "DCPAVServiceProxy" if serves_external_display(&service) => {
                let av_service = unsafe { IOAVServiceCreateWithService(kCFAllocatorDefault, (&service).into()) };
                if !av_service.is_null() {
                    return Ok((av_service, i2c_address(service)));
                }
            }
            _ => {}
        }
    }
    Err(ServiceNotFound)
}

/// Whether this `DCPAVServiceProxy` serves an external display.
/// The built-in display has one too, with a `Location` of `Embedded`.
fn serves_external_display(service: &IoObject) -> bool {
    let location = unsafe {
        IORegistryEntryCreateCFProperty(
            service.into(),
            CFString::from_static_string("Location").as_concrete_TypeRef(),
            kCFAllocatorDefault,
            kIORegistryIterateRecursively,
        )
    };
    if location.is_null() {
        return false;
    }
    let location = unsafe { CFType::wrap_under_create_rule(location) };
    location == CFString::from_static_string("External").into_CFType()
}

const I2C_ADDRESS_DDC_CI_MDCP29XX: u16 = 0xB7;

/// Returns the I2C chip address for a given service
fn i2c_address(service: IoObject) -> u16 {
    // M1 Macs use a non-standard chip address on their builtin HDMI ports: they are behind a
    // MDCP29xx DisplayPort to HDMI bridge chip, and it needs a different I2C slave address:
    // not a standard 0x37 but 0xB7.
    let mut parent: io_registry_entry_t = 0;
    unsafe {
        if IORegistryEntryGetParentEntry((&service).into(), kIOServicePlane, &mut parent) != KERN_SUCCESS {
            return I2C_ADDRESS_DDC_CI;
        }
    }
    let class_ref = unsafe {
        IORegistryEntryCreateCFProperty(
            parent,
            CFString::from_static_string("EPICProviderClass").as_concrete_TypeRef(),
            kCFAllocatorDefault,
            kIORegistryIterateRecursively,
        )
    };
    if class_ref.is_null() {
        return I2C_ADDRESS_DDC_CI;
    }
    let mcdp29xx = CFString::from_static_string("AppleDCPMCDP29XX").into_CFType();
    let class_ref = unsafe { CFType::wrap_under_create_rule(class_ref) };
    if class_ref == mcdp29xx {
        I2C_ADDRESS_DDC_CI_MDCP29XX
    } else {
        I2C_ADDRESS_DDC_CI
    }
}

fn get_service_registry_entry_path(entry: io_registry_entry_t) -> Result<String, Error> {
    let mut path_buffer = [0_i8; 1024];
    unsafe {
        kern_try!(IORegistryEntryGetPath(entry, kIOServicePlane, path_buffer.as_mut_ptr()));
        Ok(CStr::from_ptr(path_buffer.as_ptr()).to_string_lossy().into_owned())
    }
}

fn get_service_registry_entry_name(entry: io_registry_entry_t) -> Result<String, Error> {
    let mut name = [0; 128];
    unsafe {
        kern_try!(IORegistryEntryGetName(entry, name.as_mut_ptr()));
        Ok(CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned())
    }
}

#[link(name = "CoreDisplay", kind = "framework")]
extern "C" {
    // Creates an IOAVService from an existing I/O Kit service
    fn IOAVServiceCreateWithService(allocator: CFAllocatorRef, service: io_object_t) -> IOAVService;

    // Reads data over I2C from the specified IOAVService
    fn IOAVServiceReadI2C(
        service: IOAVService,
        chip_address: c_uint,
        offset: c_uint,
        output_buffer: *mut c_void,
        output_buffer_size: c_uint,
    ) -> OSStatus;

    // Writes data over I2C to the specified IOAVService
    fn IOAVServiceWriteI2C(
        service: IOAVService,
        chip_address: c_uint,
        data_address: c_uint,
        input_buffer: *const c_void,
        input_buffer_size: c_uint,
    ) -> OSStatus;
}

