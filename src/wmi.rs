//! HP WMI BIOS 接口（root\wmi 下的 hpqBIntM / hpqBIOSInt*），
//! 命令字与 OmenSuperHub / OmenMon / Win顺插件一致：
//!   0x2D 读档位  0x2E 写档位  0x27 最大风开关  0x23 温度传感器
//!   0x2C(44) 风扇拓扑   0x28 系统设计数据   0x1A 让 EC 把风扇交给软件

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use windows::core::{w, BSTR, HSTRING, Interface, IUnknown, PCWSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
    SAFEARRAYBOUND,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreate, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{
    VariantClear, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_ARRAY, VT_BSTR, VT_DISPATCH,
    VT_I4, VT_UI1, VT_UI4, VT_UNKNOWN,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemContext, IWbemLocator, IWbemServices, WbemLocator, CIM_FLAG_ARRAY,
    CIM_OBJECT, CIM_UINT32, CIM_UINT8, WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
    WBEM_GENERIC_FLAG_TYPE, WBEM_INFINITE,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BiosError {
    AccessDenied,
    NoInterface,
    Rc(u32),
    Wmi(String),
}

impl BiosError {
    pub fn message(&self) -> String {
        match self {
            BiosError::AccessDenied => "没有管理员权限，读不到 BIOS 的风扇接口".into(),
            BiosError::NoInterface => {
                "这台机器没有 HP WMI BIOS 接口（不是 HP 游戏本，或 BIOS 未提供）".into()
            }
            BiosError::Rc(3) => "BIOS 不支持这条命令".into(),
            BiosError::Rc(5) => "输入或输出长度不对".into(),
            BiosError::Rc(rc) => format!("BIOS 返回 rwReturnCode=0x{rc:X}"),
            BiosError::Wmi(m) => format!("WMI 错误：{m}"),
        }
    }
}

/// RAII：每个用到 WMI 的线程初始化一次 COM。
pub struct Com;

impl Com {
    pub fn init() -> Result<Com, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Com)
        } else {
            Err(format!("CoInitializeEx 失败：0x{:08X}", hr.0 as u32))
        }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn map_err(e: windows::core::Error) -> BiosError {
    let code = e.code().0 as u32;
    let msg = e.message();
    let lower = msg.to_ascii_lowercase();
    if code == 0x8007_0005
        || code == 0x8004_1003
        || lower.contains("denied")
        || msg.contains("拒绝访问")
    {
        BiosError::AccessDenied
    } else {
        BiosError::Wmi(format!("{msg} (0x{code:08X})"))
    }
}

pub struct HpBios {
    services: IWbemServices,
    iface: String,
    instance_path: String,
    three_fan: bool,
}

impl HpBios {
    /// 连接 root\wmi，找到 HP BIOS 接口类，并真读一次档位来区分「没权限」和「能用」。
    pub fn open() -> Result<HpBios, BiosError> {
        let locator: IWbemLocator =
            unsafe { CoCreateInstance(&WbemLocator, None::<&IUnknown>, CLSCTX_INPROC_SERVER) }
                .map_err(map_err)?;
        let empty = BSTR::from("");
        let services: IWbemServices = unsafe {
            locator.ConnectServer(
                &BSTR::from("ROOT\\WMI"),
                &empty,
                &empty,
                &empty,
                0,
                &empty,
                None::<&IWbemContext>,
            )
        }
        .map_err(map_err)?;
        // 本地 WMI 也要给代理设伪装级别，否则管理员进程调接口同样会拿到 E_ACCESSDENIED
        unsafe {
            CoSetProxyBlanket(
                &services,
                10, // RPC_C_AUTHN_WINNT
                0,  // RPC_C_AUTHZ_NONE
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
        }
        .map_err(map_err)?;

        let iface = find_interface(&services)?;
        // 普通用户枚举这个类的实例就会被拒绝（和 Win顺 插件的实测一致）
        let instance_path = find_instance_path(&services, &iface)?;
        let mut bios = HpBios {
            services,
            iface,
            instance_path,
            three_fan: false,
        };
        // 探针：真读一次档位
        let _ = bios.call(0x2D, &[0, 0, 0, 0], 128)?;
        bios.three_fan = bios.detect_three_fan();
        Ok(bios)
    }

    pub fn iface(&self) -> &str {
        &self.iface
    }

    pub fn three_fan(&self) -> bool {
        self.three_fan
    }

    /// 调一次 BIOS 命令。失败返回原因；rwReturnCode != 0 返回 Rc(code)。
    pub fn call(&self, command_type: u32, data: &[u8], out_size: u32) -> Result<Vec<u8>, BiosError> {
        let data_class = get_class(&self.services, "hpqBDataIn")?;
        let in_obj = unsafe { data_class.SpawnInstance(0) }.map_err(map_err)?;
        put_u32(&in_obj, w!("Command"), 0x20008)?;
        put_u32(&in_obj, w!("CommandType"), command_type)?;
        put_bytes(&in_obj, w!("Sign"), &[0x53, 0x45, 0x43, 0x55])?;
        put_bytes(&in_obj, w!("hpqBData"), data)?;
        put_u32(&in_obj, w!("Size"), data.len() as u32)?;

        let iface_class = get_class(&self.services, &self.iface)?;
        let method = HSTRING::from(format!("hpqBIOSInt{out_size}"));
        let mut in_sig: Option<IWbemClassObject> = None;
        let mut out_sig: Option<IWbemClassObject> = None;
        unsafe { iface_class.GetMethod(PCWSTR(method.as_ptr()), 0, &mut in_sig, &mut out_sig) }
            .map_err(map_err)?;
        let in_sig = in_sig.ok_or_else(|| {
            BiosError::Wmi(format!("{} 上没有 hpqBIOSInt{out_size} 方法", self.iface))
        })?;
        let in_params = unsafe { in_sig.SpawnInstance(0) }.map_err(map_err)?;
        put_object(&in_params, w!("InData"), &in_obj)?;

        let mut out_params: Option<IWbemClassObject> = None;
        let method_bstr = BSTR::from(method.to_string());
        unsafe {
            self.services.ExecMethod(
                &BSTR::from(&self.instance_path),
                &method_bstr,
                windows::Win32::System::Wmi::WBEM_FLAG_RETURN_WBEM_COMPLETE,
                None::<&IWbemContext>,
                &in_params,
                Some(&mut out_params),
                None,
            )
        }
        .map_err(map_err)?;
        let out_params = out_params.ok_or_else(|| BiosError::Wmi("调用没有返回".into()))?;
        let out_data = get_object_prop(&out_params, w!("OutData"))?;
        let rc = get_u32(&out_data, w!("rwReturnCode"))?;
        if rc != 0 {
            return Err(BiosError::Rc(rc));
        }
        if out_size == 0 {
            return Ok(Vec::new());
        }
        get_bytes(&out_data, w!("Data"))
    }

    /// 读实际档位（0–100）。失败返回 None。
    pub fn read_duty(&self) -> Option<(i32, i32, i32)> {
        let r = self.call(0x2D, &[0, 0, 0, 0], 128).ok()?;
        if r.len() < 2 {
            return None;
        }
        Some((
            r[0] as i32,
            r[1] as i32,
            if r.len() > 2 { r[2] as i32 } else { -1 },
        ))
    }

    /// 写档位（0–100，两路）。
    pub fn set_duty(&self, cpu: i32, gpu: i32) -> Result<(), BiosError> {
        let cpu = clamp(cpu) as u8;
        let gpu = clamp(gpu) as u8;
        let data: Vec<u8> = if self.three_fan {
            vec![cpu, gpu, ((cpu as i32 + gpu as i32) / 2) as u8]
        } else {
            vec![cpu, gpu]
        };
        self.call(0x2E, &data, 0).map(|_| ())
    }

    pub fn set_max_fan(&self, on: bool) -> Result<(), BiosError> {
        self.call(0x27, &[if on { 1 } else { 0 }], 0).map(|_| ())
    }

    pub fn read_sensor(&self, index: u8) -> i32 {
        match self.call(0x23, &[index, 0, 0, 0], 4) {
            Ok(r) if !r.is_empty() => r[0] as i32,
            _ => -1,
        }
    }

    fn detect_three_fan(&self) -> bool {
        let r = match self.call(44, &[0, 0, 0, 0], 128) {
            Ok(r) => r,
            Err(_) => return false,
        };
        if r.len() < 2 {
            return false;
        }
        // 前 4 字节每字节两个 4-bit 风扇类型，0 = 没有
        (r[1] & 0x0F) != 0
    }

    /// ACPI 热区温度（摄氏度），多个热区都返回。
    pub fn thermal_zones(&self) -> Vec<f64> {
        let mut out = Vec::new();
        let enumerator = match unsafe {
            self.services.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT CurrentTemperature FROM MSAcpi_ThermalZoneTemperature"),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None::<&IWbemContext>,
            )
        } {
            Ok(e) => e,
            Err(_) => return out,
        };
        loop {
            let mut objs: [Option<IWbemClassObject>; 1] = [None];
            let mut returned = 0u32;
            let hr = unsafe { enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned) };
            if returned == 0 || hr.is_err() {
                break;
            }
            let Some(obj) = objs[0].take() else {
                break;
            };
            if let Ok(v) = get_u32(&obj, w!("CurrentTemperature")) {
                let c = v as f64 / 10.0 - 273.15;
                if c > -20.0 && c < 150.0 {
                    out.push(c);
                }
            }
        }
        out
    }
}

fn clamp(v: i32) -> i32 {
    v.clamp(0, 100)
}

// ───────────────────────── 类与接口查找 ─────────────────────────

fn get_class(services: &IWbemServices, name: &str) -> Result<IWbemClassObject, BiosError> {
    let mut obj: Option<IWbemClassObject> = None;
    unsafe {
        services
            .GetObject(
                &BSTR::from(name),
                WBEM_GENERIC_FLAG_TYPE(0),
                None::<&IWbemContext>,
                Some(&mut obj),
                None,
            )
            .map_err(map_err)?;
    }
    obj.ok_or_else(|| BiosError::Wmi(format!("没找到 WMI 类 {name}")))
}

fn find_interface(services: &IWbemServices) -> Result<String, BiosError> {
    // 常见机型就是 hpqBIntM，先走快路
    if let Ok(cls) = get_class(services, "hpqBIntM") {
        if class_has_bios_method(&cls) {
            return Ok("hpqBIntM".into());
        }
    }
    let enumerator = unsafe {
        services.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from("SELECT * FROM meta_class WHERE __CLASS LIKE 'hpqB%'"),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None::<&IWbemContext>,
        )
    }
    .map_err(map_err)?;
    loop {
        let mut objs: [Option<IWbemClassObject>; 1] = [None];
        let mut returned = 0u32;
        let hr = unsafe { enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned) };
        if returned == 0 || hr.is_err() {
            break;
        }
        let Some(obj) = objs[0].take() else {
            break;
        };
        let Ok(name) = get_string(&obj, w!("__CLASS")) else {
            continue;
        };
        if name.to_ascii_lowercase().starts_with("hpqbdata") {
            continue;
        }
        if class_has_bios_method(&obj) {
            return Ok(name);
        }
    }
    Err(BiosError::NoInterface)
}

fn find_instance_path(services: &IWbemServices, iface: &str) -> Result<String, BiosError> {
    let query = BSTR::from(format!("SELECT * FROM {iface}"));
    let enumerator = unsafe {
        services.ExecQuery(
            &BSTR::from("WQL"),
            &query,
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None::<&IWbemContext>,
        )
    }
    .map_err(map_err)?;
    let mut objs: [Option<IWbemClassObject>; 1] = [None];
    let mut returned = 0u32;
    let hr = unsafe { enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned) };
    if hr.is_err() {
        let e: windows::core::Error = hr.into();
        return Err(map_err(e));
    }
    let Some(obj) = objs[0].take() else {
        return Err(BiosError::Wmi(format!("{iface} 没有实例")));
    };
    if let Ok(path) = get_string(&obj, w!("__PATH")) {
        if !path.is_empty() {
            return Ok(path);
        }
    }
    // 退而求其次：用类名拼路径
    if let Ok(rel) = get_string(&obj, w!("__RELPATH")) {
        if !rel.is_empty() {
            return Ok(format!("{iface}.{rel}"));
        }
    }
    Err(BiosError::Wmi(format!("读不到 {iface} 的实例路径")))
}

fn class_has_bios_method(cls: &IWbemClassObject) -> bool {
    if unsafe { cls.BeginMethodEnumeration(0) }.is_err() {
        return false;
    }
    let mut found = false;
    for _ in 0..64 {
        let mut name = BSTR::default();
        let mut in_sig: Option<IWbemClassObject> = None;
        let mut out_sig: Option<IWbemClassObject> = None;
        let res = unsafe { cls.NextMethod(0, &mut name, &mut in_sig, &mut out_sig) };
        if res.is_err() {
            break;
        }
        let s = name.to_string();
        if s.is_empty() {
            break;
        }
        if s.starts_with("hpqBIOSInt") {
            found = true;
            break;
        }
    }
    unsafe {
        let _ = cls.EndMethodEnumeration();
    }
    found
}

// ───────────────────────── VARIANT 读写小工具 ─────────────────────────

fn put_u32(obj: &IWbemClassObject, name: PCWSTR, value: u32) -> Result<(), BiosError> {
    let var = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_I4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    lVal: value as i32,
                },
            }),
        },
    };
    unsafe { obj.Put(name, 0, &var, CIM_UINT32.0) }.map_err(map_err)
}

fn put_bytes(obj: &IWbemClassObject, name: PCWSTR, bytes: &[u8]) -> Result<(), BiosError> {
    let bound = SAFEARRAYBOUND {
        cElements: bytes.len() as u32,
        lLbound: 0,
    };
    let psa = unsafe { SafeArrayCreate(VT_UI1, 1, &bound) };
    if psa.is_null() {
        return Err(BiosError::Wmi("SafeArrayCreate 失败".into()));
    }
    unsafe {
        let mut ptr: *mut c_void = std::ptr::null_mut();
        if let Err(e) = SafeArrayAccessData(psa, &mut ptr) {
            let _ = SafeArrayDestroy(psa);
            return Err(map_err(e));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        if let Err(e) = SafeArrayUnaccessData(psa) {
            let _ = SafeArrayDestroy(psa);
            return Err(map_err(e));
        }
    }
    let mut var = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_ARRAY | VT_UI1,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { parray: psa },
            }),
        },
    };
    let res = unsafe { obj.Put(name, 0, &var, CIM_UINT8.0 | CIM_FLAG_ARRAY.0) };
    unsafe {
        let _ = VariantClear(&mut var);
    }
    res.map_err(map_err)
}

fn put_object(
    obj: &IWbemClassObject,
    name: PCWSTR,
    value: &IWbemClassObject,
) -> Result<(), BiosError> {
    let unk: IUnknown = value.cast().map_err(map_err)?;
    let mut var = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UNKNOWN,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    punkVal: ManuallyDrop::new(Some(unk)),
                },
            }),
        },
    };
    let res = unsafe { obj.Put(name, 0, &var, CIM_OBJECT.0) };
    unsafe {
        let _ = VariantClear(&mut var);
    }
    res.map_err(map_err)
}

fn get_string(obj: &IWbemClassObject, name: PCWSTR) -> Result<String, BiosError> {
    let mut var = VARIANT::default();
    unsafe { obj.Get(name, 0, &mut var, None, None) }.map_err(map_err)?;
    let vt = unsafe { var.Anonymous.Anonymous.vt };
    let out = if vt == VT_BSTR {
        let b: &BSTR = unsafe { &var.Anonymous.Anonymous.Anonymous.bstrVal };
        Ok(b.to_string())
    } else {
        Err(BiosError::Wmi(format!("属性不是字符串（vt={}）", vt.0)))
    };
    unsafe {
        let _ = VariantClear(&mut var);
    }
    out
}

fn get_u32(obj: &IWbemClassObject, name: PCWSTR) -> Result<u32, BiosError> {
    let mut var = VARIANT::default();
    unsafe { obj.Get(name, 0, &mut var, None, None) }.map_err(map_err)?;
    let vt = unsafe { var.Anonymous.Anonymous.vt };
    let out: Result<u32, BiosError> = if vt == VT_I4 {
        Ok(unsafe { var.Anonymous.Anonymous.Anonymous.lVal } as u32)
    } else if vt == VT_UI4 {
        Ok(unsafe { var.Anonymous.Anonymous.Anonymous.ulVal })
    } else {
        Err(BiosError::Wmi(format!("属性不是整数（vt={}）", vt.0)))
    };
    unsafe {
        let _ = VariantClear(&mut var);
    }
    out
}

fn get_bytes(obj: &IWbemClassObject, name: PCWSTR) -> Result<Vec<u8>, BiosError> {
    let mut var = VARIANT::default();
    unsafe { obj.Get(name, 0, &mut var, None, None) }.map_err(map_err)?;
    let vt = unsafe { var.Anonymous.Anonymous.vt };
    let out = if vt == (VT_ARRAY | VT_UI1) {
        let psa = unsafe { var.Anonymous.Anonymous.Anonymous.parray };
        if psa.is_null() {
            Err(BiosError::Wmi("字节数组为空".into()))
        } else {
            unsafe {
                let lb = SafeArrayGetLBound(psa, 1).map_err(map_err)?;
                let ub = SafeArrayGetUBound(psa, 1).map_err(map_err)?;
                let len = (ub - lb + 1).max(0) as usize;
                let mut ptr: *mut c_void = std::ptr::null_mut();
                SafeArrayAccessData(psa, &mut ptr).map_err(map_err)?;
                let slice = std::slice::from_raw_parts(ptr as *const u8, len);
                let v = slice.to_vec();
                SafeArrayUnaccessData(psa).map_err(map_err)?;
                Ok(v)
            }
        }
    } else {
        Err(BiosError::Wmi(format!("属性不是字节数组（vt={}）", vt.0)))
    };
    unsafe {
        let _ = VariantClear(&mut var);
    }
    out
}

fn get_object_prop(obj: &IWbemClassObject, name: PCWSTR) -> Result<IWbemClassObject, BiosError> {
    let mut var = VARIANT::default();
    unsafe { obj.Get(name, 0, &mut var, None, None) }.map_err(map_err)?;
    let vt = unsafe { var.Anonymous.Anonymous.vt };
    let out = if vt == VT_UNKNOWN {
        let opt: &Option<IUnknown> =
            unsafe { &var.Anonymous.Anonymous.Anonymous.punkVal };
        match opt.clone() {
            Some(u) => u.cast::<IWbemClassObject>().map_err(map_err),
            None => Err(BiosError::Wmi("OutData 为空".into())),
        }
    } else if vt == VT_DISPATCH {
        let opt: &Option<windows::Win32::System::Com::IDispatch> =
            unsafe { &var.Anonymous.Anonymous.Anonymous.pdispVal };
        match opt.clone() {
            Some(d) => d.cast::<IWbemClassObject>().map_err(map_err),
            None => Err(BiosError::Wmi("OutData 为空".into())),
        }
    } else {
        Err(BiosError::Wmi(format!("OutData 的类型不对（vt={}）", vt.0)))
    };
    unsafe {
        let _ = VariantClear(&mut var);
    }
    out
}


// ───────────────────────── 诊断（--probe --diag） ─────────────────────────

fn fmt_err(e: &windows::core::Error) -> String {
    let code = e.code().0 as u32;
    let msg = e.message();
    if msg.is_empty() {
        format!("0x{code:08X}")
    } else {
        format!("0x{code:08X} {msg}")
    }
}

fn fmt_bios_err(e: &BiosError) -> String {
    match e {
        BiosError::AccessDenied => "AccessDenied".into(),
        BiosError::NoInterface => "NoInterface".into(),
        BiosError::Rc(rc) => format!("Rc(0x{rc:X})"),
        BiosError::Wmi(m) => format!("Wmi({m})"),
    }
}

/// 逐步跑一遍 WMI 管线，每一步都报告结果，不因失败中断。调用前需已初始化 COM。
pub fn diag() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let empty = BSTR::from("");

    let locator: IWbemLocator = match unsafe {
        CoCreateInstance(&WbemLocator, None::<&IUnknown>, CLSCTX_INPROC_SERVER)
    } {
        Ok(l) => {
            out.push("1 CoCreateInstance(WbemLocator): ok".into());
            l
        }
        Err(e) => {
            out.push(format!("1 CoCreateInstance(WbemLocator): {}", fmt_err(&e)));
            return out;
        }
    };

    let services: IWbemServices = match unsafe {
        locator.ConnectServer(
            &BSTR::from("ROOT\\WMI"),
            &empty,
            &empty,
            &empty,
            0,
            &empty,
            None::<&IWbemContext>,
        )
    } {
        Ok(s) => {
            out.push("2 ConnectServer(ROOT\\WMI): ok".into());
            s
        }
        Err(e) => {
            out.push(format!("2 ConnectServer(ROOT\\WMI): {}", fmt_err(&e)));
            return out;
        }
    };

    // 3 没有 blanket 时 GetObject / ExecQuery
    match get_class(&services, "hpqBIntM") {
        Ok(cls) => out.push(format!(
            "3a GetObject(hpqBIntM) 无blanket: ok, has_bios_method={}",
            class_has_bios_method(&cls)
        )),
        Err(e) => out.push(format!("3a GetObject(hpqBIntM) 无blanket: {}", fmt_bios_err(&e))),
    }
    match unsafe {
        services.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from("SELECT * FROM meta_class WHERE __CLASS LIKE 'hpqB%'"),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None::<&IWbemContext>,
        )
    } {
        Ok(_) => out.push("3b ExecQuery(meta_class) 无blanket: ok".into()),
        Err(e) => out.push(format!("3b ExecQuery(meta_class) 无blanket: {}", fmt_err(&e))),
    }

    // 4 设置 blanket
    match unsafe {
        CoSetProxyBlanket(
            &services,
            10,
            0,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
    } {
        Ok(()) => out.push("4 CoSetProxyBlanket: ok".into()),
        Err(e) => out.push(format!("4 CoSetProxyBlanket: {}", fmt_err(&e))),
    }

    // 5 blanket 之后
    match get_class(&services, "hpqBIntM") {
        Ok(cls) => out.push(format!(
            "5a GetObject(hpqBIntM): ok, has_bios_method={}",
            class_has_bios_method(&cls)
        )),
        Err(e) => out.push(format!("5a GetObject(hpqBIntM): {}", fmt_bios_err(&e))),
    }
    match find_instance_path(&services, "hpqBIntM") {
        Ok(p) => out.push(format!("5b find_instance_path: {p}")),
        Err(e) => out.push(format!("5b find_instance_path: {}", fmt_bios_err(&e))),
    }
    match find_interface(&services) {
        Ok(n) => out.push(format!("5c find_interface: {n}")),
        Err(e) => out.push(format!("5c find_interface: {}", fmt_bios_err(&e))),
    }

    // 6 用 open() 的真实路径
    match HpBios::open() {
        Ok(b) => {
            out.push(format!(
                "6 HpBios::open: ok iface={} path={} three_fan={}",
                b.iface, b.instance_path, b.three_fan
            ));
            out.push(format!(
                "6b duty={:?} sensor0={} sensor1={} zones={:?}",
                b.read_duty(),
                b.read_sensor(0),
                b.read_sensor(1),
                b.thermal_zones()
            ));
            return out;
        }
        Err(e) => out.push(format!("6 HpBios::open: {}", fmt_bios_err(&e))),
    }

    // 7 手工拆开 call() 的每一步
    let iface_cls = match get_class(&services, "hpqBIntM") {
        Ok(c) => c,
        Err(e) => {
            out.push(format!("7 GetObject(hpqBIntM): {}", fmt_bios_err(&e)));
            return out;
        }
    };
    let data_cls = match get_class(&services, "hpqBDataIn") {
        Ok(c) => {
            out.push("7a GetObject(hpqBDataIn): ok".into());
            c
        }
        Err(e) => {
            out.push(format!("7a GetObject(hpqBDataIn): {}", fmt_bios_err(&e)));
            return out;
        }
    };
    let in_obj = match unsafe { data_cls.SpawnInstance(0) } {
        Ok(o) => {
            out.push("7b SpawnInstance(hpqBDataIn): ok".into());
            o
        }
        Err(e) => {
            out.push(format!("7b SpawnInstance(hpqBDataIn): {}", fmt_err(&e)));
            return out;
        }
    };
    out.push(match put_u32(&in_obj, w!("Command"), 0x20008) {
        Ok(()) => "7c Put Command: ok".into(),
        Err(e) => format!("7c Put Command: {}", fmt_bios_err(&e)),
    });
    out.push(match put_u32(&in_obj, w!("CommandType"), 0x2D) {
        Ok(()) => "7d Put CommandType: ok".into(),
        Err(e) => format!("7d Put CommandType: {}", fmt_bios_err(&e)),
    });
    out.push(match put_bytes(&in_obj, w!("Sign"), &[0x53, 0x45, 0x43, 0x55]) {
        Ok(()) => "7e Put Sign: ok".into(),
        Err(e) => format!("7e Put Sign: {}", fmt_bios_err(&e)),
    });
    out.push(match put_bytes(&in_obj, w!("hpqBData"), &[0, 0, 0, 0]) {
        Ok(()) => "7f Put hpqBData: ok".into(),
        Err(e) => format!("7f Put hpqBData: {}", fmt_bios_err(&e)),
    });
    out.push(match put_u32(&in_obj, w!("Size"), 4) {
        Ok(()) => "7g Put Size: ok".into(),
        Err(e) => format!("7g Put Size: {}", fmt_bios_err(&e)),
    });

    let mut in_sig: Option<IWbemClassObject> = None;
    let mut out_sig: Option<IWbemClassObject> = None;
    match unsafe {
        iface_cls.GetMethod(w!("hpqBIOSInt128"), 0, &mut in_sig, &mut out_sig)
    } {
        Ok(()) => out.push(format!(
            "7h GetMethod(hpqBIOSInt128): ok in_sig={} out_sig={}",
            in_sig.is_some(),
            out_sig.is_some()
        )),
        Err(e) => out.push(format!("7h GetMethod(hpqBIOSInt128): {}", fmt_err(&e))),
    }
    let Some(in_sig) = in_sig else {
        out.push("7i 没有入参签名，停".into());
        return out;
    };
    let in_params = match unsafe { in_sig.SpawnInstance(0) } {
        Ok(p) => {
            out.push("7i SpawnInstance(in_sig): ok".into());
            p
        }
        Err(e) => {
            out.push(format!("7i SpawnInstance(in_sig): {}", fmt_err(&e)));
            return out;
        }
    };
    out.push(match put_object(&in_params, w!("InData"), &in_obj) {
        Ok(()) => "7j Put InData(VT_UNKNOWN): ok".into(),
        Err(e) => format!("7j Put InData(VT_UNKNOWN): {}", fmt_bios_err(&e)),
    });

    let path = match find_instance_path(&services, "hpqBIntM") {
        Ok(p) => p,
        Err(e) => {
            out.push(format!("7k find_instance_path: {}", fmt_bios_err(&e)));
            return out;
        }
    };
    let mut out_params: Option<IWbemClassObject> = None;
    match unsafe {
        services.ExecMethod(
            &BSTR::from(path.as_str()),
            &BSTR::from("hpqBIOSInt128"),
            windows::Win32::System::Wmi::WBEM_FLAG_RETURN_WBEM_COMPLETE,
            None::<&IWbemContext>,
            &in_params,
            Some(&mut out_params),
            None,
        )
    } {
        Ok(()) => out.push(format!("7l ExecMethod: ok, out_params={}", out_params.is_some())),
        Err(e) => out.push(format!("7l ExecMethod: {}", fmt_err(&e))),
    }
    if let Some(op) = out_params {
        match get_object_prop(&op, w!("OutData")) {
            Ok(od) => {
                out.push("7m Get OutData: ok".into());
                match get_u32(&od, w!("rwReturnCode")) {
                    Ok(rc) => out.push(format!("7n rwReturnCode={rc}")),
                    Err(e) => out.push(format!("7n rwReturnCode: {}", fmt_bios_err(&e))),
                }
                match get_bytes(&od, w!("Data")) {
                    Ok(d) => out.push(format!("7o Data len={} head={:?}", d.len(), &d[..d.len().min(8)])),
                    Err(e) => out.push(format!("7o Data: {}", fmt_bios_err(&e))),
                }
            }
            Err(e) => out.push(format!("7m Get OutData: {}", fmt_bios_err(&e))),
        }
    }
    out
}
