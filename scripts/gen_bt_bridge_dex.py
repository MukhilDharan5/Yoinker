#!/usr/bin/env python3
"""Reproducible Dalvik DEX builder for YoinkerBtBridge.

Generates a minimal (~3 KB) standalone DEX helper executed on Android over ADB via:
  CLASSPATH=/data/local/tmp/yoinker-bt-<sha256>.dex app_process /system/bin YoinkerBtBridge <cmd> [args]

Equivalent Java behavior (running strictly under existing ADB uid=2000 shell permissions,
without installing a companion APK, requesting root, or bypassing SELinux):

```java
public class YoinkerBtBridge {
    private static void printActive(BluetoothAdapter a, int profile, String tag) {
        for (Object obj : a.getActiveDevices(profile)) {
            if (obj != null) {
                BluetoothDevice d = (BluetoothDevice) obj;
                System.out.println(tag + "=" + d.getAddress());
            }
        }
    }

    private static void printStatus(Context ctx, BluetoothAdapter a) {
        System.out.println("PKG=" + ctx.getPackageName());
        System.out.println("ADAPTER_STATE=" + a.getState());
        System.out.println("ADAPTER_NAME=" + a.getName());
        printActive(a, 2 /* A2DP */, "ACTIVE_A2DP");
        printActive(a, 1 /* HEADSET */, "ACTIVE_HFP");
        printActive(a, 22 /* LE_AUDIO */, "ACTIVE_LEA");
        for (Object obj : a.getBondedDevices()) {
            BluetoothDevice d = (BluetoothDevice) obj;
            System.out.println("DEVICE=" + d.getAddress() + "|" + d.isConnected() + "|" + d.getBondState() + "|" + d.getName());
        }
    }

    public static void main(String[] args) {
        try {
            Looper.prepareMainLooper();
            ActivityThread.initializeMainlineModules();
            Context ctx = ActivityThread.systemMain().getSystemContext().createPackageContext("com.android.shell", 0);
            BluetoothManager bm = (BluetoothManager) ctx.getSystemService(BluetoothManager.class);
            BluetoothAdapter a = bm != null ? bm.getAdapter() : null;
            if (a == null) { System.out.println("ERR=NULL_ADAPTER"); System.exit(2); }
            String cmd = args.length > 0 ? args[0] : "status";
            if ("probe".equals(cmd) || "status".equals(cmd)) {
                printStatus(ctx, a);
            } else if ("connect".equals(cmd) && args.length >= 2) {
                System.out.println("RC=" + a.getRemoteDevice(args[1]).connect());
            } else if ("disconnect".equals(cmd) && args.length >= 2) {
                System.out.println("RC=" + a.getRemoteDevice(args[1]).disconnect());
            } else if ("set-active".equals(cmd) && args.length >= 2) {
                int mask = args.length >= 3 ? Integer.parseInt(args[2]) : 2;
                System.out.println("ACTIVE_RC=" + a.setActiveDevice(a.getRemoteDevice(args[1]), mask));
            } else {
                System.out.println("ERR=UNKNOWN_CMD");
                System.exit(2);
            }
        } catch (Throwable t) {
            System.out.println("ERR=" + t.toString());
            t.printStackTrace(System.err);
            System.exit(4);
        }
    }
}
```
"""

import hashlib
import struct
import zlib
from pathlib import Path


def uleb128(n: int) -> bytes:
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n == 0:
            out.append(b)
            return bytes(out)
        out.append(b | 0x80)


def mutf8_item(s: str) -> bytes:
    raw = s.encode("utf-8")
    return uleb128(len(s)) + raw + b"\x00"


class DexBuilder:
    def __init__(self) -> None:
        self.strings: set[str] = set()
        self.types: set[str] = set()
        self.protos: set[tuple[str, tuple[str, ...]]] = set()
        self.fields: list[tuple[str, str, str]] = []
        self.methods: list[tuple[str, str, str, tuple[str, ...]]] = []

    def add_string(self, s: str) -> str:
        self.strings.add(s)
        return s

    def add_type(self, desc: str) -> str:
        self.add_string(desc)
        self.types.add(desc)
        return desc

    def add_proto(self, ret: str, params: tuple[str, ...]) -> tuple[str, tuple[str, ...]]:
        self.add_type(ret)
        for p in params:
            self.add_type(p)
        shorty = self._shorty(ret) + "".join(self._shorty(p) for p in params)
        self.add_string(shorty)
        proto = (ret, params)
        self.protos.add(proto)
        return proto

    @staticmethod
    def _shorty(desc: str) -> str:
        return "L" if desc.startswith("L") or desc.startswith("[") else desc

    def add_field(self, cls: str, name: str, typ: str) -> tuple[str, str, str]:
        self.add_type(cls)
        self.add_string(name)
        self.add_type(typ)
        item = (cls, name, typ)
        if item not in self.fields:
            self.fields.append(item)
        return item

    def add_method(
        self, cls: str, name: str, ret: str, params: tuple[str, ...]
    ) -> tuple[str, str, str, tuple[str, ...]]:
        self.add_type(cls)
        self.add_string(name)
        self.add_proto(ret, params)
        item = (cls, name, ret, params)
        if item not in self.methods:
            self.methods.append(item)
        return item

    def build(self, class_desc: str, super_desc: str, method_defs: list[dict]) -> bytes:
        self.add_type(class_desc)
        self.add_type(super_desc)
        for m in method_defs:
            self.add_method(class_desc, m["name"], m["ret"], m["params"])

        sorted_strings = sorted(self.strings, key=lambda s: s.encode("utf-8"))
        str_idx = {s: i for i, s in enumerate(sorted_strings)}

        sorted_types = sorted(self.types, key=lambda t: str_idx[t])
        type_idx = {t: i for i, t in enumerate(sorted_types)}

        def proto_sort_key(p: tuple[str, tuple[str, ...]]):
            ret, params = p
            return (type_idx[ret], tuple(type_idx[x] for x in params))

        sorted_protos = sorted(self.protos, key=proto_sort_key)
        proto_idx = {p: i for i, p in enumerate(sorted_protos)}

        sorted_fields = sorted(
            self.fields,
            key=lambda f: (type_idx[f[0]], str_idx[f[1]], type_idx[f[2]]),
        )
        field_idx = {f: i for i, f in enumerate(sorted_fields)}

        sorted_methods = sorted(
            self.methods,
            key=lambda m: (type_idx[m[0]], str_idx[m[1]], proto_idx[(m[2], m[3])]),
        )
        method_idx = {m: i for i, m in enumerate(sorted_methods)}

        data = bytearray()
        data_base = (
            112
            + 4 * len(sorted_strings)
            + 4 * len(sorted_types)
            + 12 * len(sorted_protos)
            + 8 * len(sorted_fields)
            + 8 * len(sorted_methods)
            + 32
        )

        def alloc(blob: bytes, align: int = 1) -> int:
            while (data_base + len(data)) % align != 0:
                data.append(0)
            off = data_base + len(data)
            data.extend(blob)
            return off

        proto_param_offs: dict[tuple[str, tuple[str, ...]], int] = {}
        for p in sorted_protos:
            _, params = p
            if params:
                tl = struct.pack("<I", len(params)) + b"".join(
                    struct.pack("<H", type_idx[x]) for x in params
                )
                proto_param_offs[p] = alloc(tl, 4)
            else:
                proto_param_offs[p] = 0

        str_data_offs = [alloc(mutf8_item(s), 1) for s in sorted_strings]

        direct_methods = [m for m in method_defs if m["direct"]]
        virtual_methods = [m for m in method_defs if not m["direct"]]
        direct_methods.sort(key=lambda m: method_idx[(class_desc, m["name"], m["ret"], m["params"])])
        virtual_methods.sort(key=lambda m: method_idx[(class_desc, m["name"], m["ret"], m["params"])])

        ctx = {
            "str": str_idx,
            "type": type_idx,
            "proto": proto_idx,
            "field": field_idx,
            "method": method_idx,
        }

        code_offs = {}
        for m in direct_methods + virtual_methods:
            insns_bytes, tries_bytes = m["codegen"](ctx)
            insns_units = len(insns_bytes) // 2
            tries_cnt = m.get("tries_count", 0)
            pad = b"\x00\x00" if (tries_cnt > 0 and insns_units % 2 == 1) else b""
            code_hdr = struct.pack(
                "<HHHHII",
                m["regs"],
                m["ins"],
                m["outs"],
                tries_cnt,
                0,
                insns_units,
            )
            code_offs[m["name"]] = alloc(code_hdr + insns_bytes + pad + tries_bytes, 4)

        class_data = bytearray()
        class_data.extend(uleb128(0))
        class_data.extend(uleb128(0))
        class_data.extend(uleb128(len(direct_methods)))
        class_data.extend(uleb128(len(virtual_methods)))
        for lst in (direct_methods, virtual_methods):
            prev = 0
            for m in lst:
                mid = method_idx[(class_desc, m["name"], m["ret"], m["params"])]
                class_data.extend(uleb128(mid - prev))
                class_data.extend(uleb128(m["access"]))
                class_data.extend(uleb128(code_offs[m["name"]]))
                prev = mid
        class_data_off = alloc(bytes(class_data), 1)

        while (data_base + len(data)) % 4 != 0:
            data.append(0)
        map_off = data_base + len(data)

        string_ids_bytes = b"".join(struct.pack("<I", off) for off in str_data_offs)
        type_ids_bytes = b"".join(struct.pack("<I", str_idx[t]) for t in sorted_types)
        proto_ids_bytes = b"".join(
            struct.pack(
                "<III",
                str_idx[self._shorty(p[0]) + "".join(self._shorty(x) for x in p[1])],
                type_idx[p[0]],
                proto_param_offs[p],
            )
            for p in sorted_protos
        )
        field_ids_bytes = b"".join(
            struct.pack("<HHI", type_idx[f[0]], type_idx[f[2]], str_idx[f[1]])
            for f in sorted_fields
        )
        method_ids_bytes = b"".join(
            struct.pack("<HHI", type_idx[m[0]], proto_idx[(m[2], m[3])], str_idx[m[1]])
            for m in sorted_methods
        )
        class_defs_bytes = struct.pack(
            "<IIIIIIII",
            type_idx[class_desc],
            0x0001,
            type_idx[super_desc],
            0,
            0xFFFFFFFF,
            0,
            class_data_off,
            0,
        )

        off_strings = 112
        off_types = off_strings + len(string_ids_bytes)
        off_protos = off_types + len(type_ids_bytes)
        off_fields = off_protos + len(proto_ids_bytes)
        off_methods = off_fields + len(field_ids_bytes)
        off_classes = off_methods + len(method_ids_bytes)
        assert off_classes + len(class_defs_bytes) == data_base

        map_items = [
            (0x0000, 1, 0),
            (0x0001, len(sorted_strings), off_strings),
            (0x0002, len(sorted_types), off_types),
            (0x0003, len(sorted_protos), off_protos),
            (0x0004, len(sorted_fields), off_fields),
            (0x0005, len(sorted_methods), off_methods),
            (0x0006, 1, off_classes),
            (0x1000, 1, map_off),
        ]
        if any(v != 0 for v in proto_param_offs.values()):
            first_tl = min(v for v in proto_param_offs.values() if v != 0)
            cnt_tl = sum(1 for v in proto_param_offs.values() if v != 0)
            map_items.append((0x1001, cnt_tl, first_tl))
        map_items.append((0x2000, 1, class_data_off))
        map_items.append((0x2001, len(direct_methods) + len(virtual_methods), min(code_offs.values())))
        map_items.append((0x2002, len(sorted_strings), str_data_offs[0]))
        map_items.sort(key=lambda item: item[2])

        map_bytes = struct.pack("<I", len(map_items)) + b"".join(
            struct.pack("<HHII", typ, 0, size, offset) for typ, size, offset in map_items
        )
        data.extend(map_bytes)

        file_size = data_base + len(data)
        header = struct.pack(
            "<8sI20sIIIIIIIIIIIIIIIIIIII",
            b"dex\n035\x00",
            0,
            b"\x00" * 20,
            file_size,
            112,
            0x12345678,
            0,
            0,
            map_off,
            len(sorted_strings),
            off_strings,
            len(sorted_types),
            off_types,
            len(sorted_protos),
            off_protos,
            len(sorted_fields),
            off_fields,
            len(sorted_methods),
            off_methods,
            1,
            off_classes,
            len(data),
            data_base,
        )
        body = (
            header
            + string_ids_bytes
            + type_ids_bytes
            + proto_ids_bytes
            + field_ids_bytes
            + method_ids_bytes
            + class_defs_bytes
            + bytes(data)
        )
        sig = hashlib.sha1(body[32:]).digest()
        body = body[:12] + sig + body[32:]
        csum = zlib.adler32(body[12:]) & 0xFFFFFFFF
        return body[:8] + struct.pack("<I", csum) + body[12:]


class Asm:
    def __init__(self, ctx: dict) -> None:
        self.ctx = ctx
        self.buf = bytearray()
        self.labels: dict[str, int] = {}
        self.fixups: list[tuple[int, str, str]] = []

    def uoff(self) -> int:
        return len(self.buf) // 2

    def label(self, name: str) -> None:
        self.labels[name] = self.uoff()

    def sget_obj(self, reg: int, fld: tuple) -> None:
        self.buf.extend(struct.pack("<BBH", 0x62, reg, self.ctx["field"][fld]))

    def const_4(self, reg: int, val: int) -> None:
        self.buf.extend(struct.pack("<BB", 0x12, (val & 0xF) << 4 | (reg & 0xF)))

    def const_16(self, reg: int, val: int) -> None:
        self.buf.extend(struct.pack("<BBh", 0x13, reg, val))

    def const_str(self, reg: int, s: str) -> None:
        self.buf.extend(struct.pack("<BBH", 0x1A, reg, self.ctx["str"][s]))

    def const_cls(self, reg: int, typ: str) -> None:
        self.buf.extend(struct.pack("<BBH", 0x1C, reg, self.ctx["type"][typ]))

    def new_inst(self, reg: int, typ: str) -> None:
        self.buf.extend(struct.pack("<BBH", 0x22, reg, self.ctx["type"][typ]))

    def check_cast(self, reg: int, typ: str) -> None:
        self.buf.extend(struct.pack("<BBH", 0x1F, reg, self.ctx["type"][typ]))

    def array_len(self, dst: int, arr: int) -> None:
        self.buf.extend(struct.pack("<BB", 0x21, (arr << 4) | dst))

    def aget_obj(self, dst: int, arr: int, idx: int) -> None:
        self.buf.extend(struct.pack("<BBBB", 0x46, dst, arr, idx))

    def move_res(self, reg: int) -> None:
        self.buf.extend(struct.pack("<BB", 0x0A, reg))

    def move_res_obj(self, reg: int) -> None:
        self.buf.extend(struct.pack("<BB", 0x0C, reg))

    def move_exc(self, reg: int) -> None:
        self.buf.extend(struct.pack("<BB", 0x0D, reg))

    def inv(self, opc: int, m: tuple, args: tuple[int, ...]) -> None:
        n = len(args)
        a = list(args) + [0] * (5 - n)
        self.buf.extend(
            struct.pack(
                "<BBHBB",
                opc,
                (n << 4) | a[4],
                self.ctx["method"][m],
                a[0] | (a[1] << 4),
                a[2] | (a[3] << 4),
            )
        )

    def inv_virt(self, m: tuple, *args: int) -> None:
        self.inv(0x6E, m, args)

    def inv_direct(self, m: tuple, *args: int) -> None:
        self.inv(0x70, m, args)

    def inv_static(self, m: tuple, *args: int) -> None:
        self.inv(0x71, m, args)

    def inv_iface(self, m: tuple, *args: int) -> None:
        self.inv(0x72, m, args)

    def if_eqz(self, reg: int, lbl: str) -> None:
        self.fixups.append((len(self.buf), "h2", lbl))
        self.buf.extend(struct.pack("<BBh", 0x38, reg, 0))

    def if_nez(self, reg: int, lbl: str) -> None:
        self.fixups.append((len(self.buf), "h2", lbl))
        self.buf.extend(struct.pack("<BBh", 0x39, reg, 0))

    def if_lt(self, a: int, b: int, lbl: str) -> None:
        self.fixups.append((len(self.buf), "h2", lbl))
        self.buf.extend(struct.pack("<BBh", 0x34, (b << 4) | a, 0))

    def if_ge(self, a: int, b: int, lbl: str) -> None:
        self.fixups.append((len(self.buf), "h2", lbl))
        self.buf.extend(struct.pack("<BBh", 0x35, (b << 4) | a, 0))

    def goto16(self, lbl: str) -> None:
        self.fixups.append((len(self.buf), "h2", lbl))
        self.buf.extend(struct.pack("<BBh", 0x29, 0, 0))

    def ret_void(self) -> None:
        self.buf.extend(struct.pack("<BB", 0x0E, 0))

    def finish(self) -> bytes:
        for byte_pos, kind, lbl in self.fixups:
            assert kind == "h2"
            rel = self.labels[lbl] - (byte_pos // 2)
            struct.pack_into("<h", self.buf, byte_pos + 2, rel)
        return bytes(self.buf)


def build_dex() -> bytes:
    d = DexBuilder()
    cls = "LYoinkerBtBridge;"
    obj = "Ljava/lang/Object;"
    str_t = "Ljava/lang/String;"
    str_arr = "[Ljava/lang/String;"
    looper = "Landroid/os/Looper;"
    at_t = "Landroid/app/ActivityThread;"
    ctx_impl_t = "Landroid/app/ContextImpl;"
    ctx_t = "Landroid/content/Context;"
    cls_t = "Ljava/lang/Class;"
    bm_t = "Landroid/bluetooth/BluetoothManager;"
    adapter_t = "Landroid/bluetooth/BluetoothAdapter;"
    dev_t = "Landroid/bluetooth/BluetoothDevice;"
    list_t = "Ljava/util/List;"
    set_t = "Ljava/util/Set;"
    iter_t = "Ljava/util/Iterator;"
    sys_t = "Ljava/lang/System;"
    ps_t = "Ljava/io/PrintStream;"
    sb_t = "Ljava/lang/StringBuilder;"
    thr_t = "Ljava/lang/Throwable;"
    int_t = "Ljava/lang/Integer;"

    m_looper = d.add_method(looper, "prepareMainLooper", "V", ())
    m_init_ml = d.add_method(at_t, "initializeMainlineModules", "V", ())
    m_sys_main = d.add_method(at_t, "systemMain", at_t, ())
    m_get_sys_ctx = d.add_method(at_t, "getSystemContext", ctx_impl_t, ())
    m_create_pkg_ctx = d.add_method(ctx_t, "createPackageContext", ctx_t, (str_t, "I"))
    m_get_sys_svc = d.add_method(ctx_t, "getSystemService", obj, (cls_t,))
    m_get_pkg = d.add_method(ctx_t, "getPackageName", str_t, ())
    m_bm_adapter = d.add_method(bm_t, "getAdapter", adapter_t, ())

    m_state = d.add_method(adapter_t, "getState", "I", ())
    m_name = d.add_method(adapter_t, "getName", str_t, ())
    m_bonded = d.add_method(adapter_t, "getBondedDevices", set_t, ())
    m_active_devs = d.add_method(adapter_t, "getActiveDevices", list_t, ("I",))
    m_remote = d.add_method(adapter_t, "getRemoteDevice", dev_t, (str_t,))
    m_set_active = d.add_method(adapter_t, "setActiveDevice", "Z", (dev_t, "I"))

    m_dev_addr = d.add_method(dev_t, "getAddress", str_t, ())
    m_dev_name = d.add_method(dev_t, "getName", str_t, ())
    m_dev_conn = d.add_method(dev_t, "isConnected", "Z", ())
    m_dev_bond = d.add_method(dev_t, "getBondState", "I", ())
    m_dev_connect = d.add_method(dev_t, "connect", "I", ())
    m_dev_disconnect = d.add_method(dev_t, "disconnect", "I", ())

    m_set_iter = d.add_method(set_t, "iterator", iter_t, ())
    m_list_iter = d.add_method(list_t, "iterator", iter_t, ())
    m_hasnext = d.add_method(iter_t, "hasNext", "Z", ())
    m_next = d.add_method(iter_t, "next", obj, ())

    m_str_eq = d.add_method(str_t, "equals", "Z", (obj,))
    m_parse_int = d.add_method(int_t, "parseInt", "I", (str_t,))
    m_println = d.add_method(ps_t, "println", "V", (str_t,))
    m_exit = d.add_method(sys_t, "exit", "V", ("I",))

    m_sb_init = d.add_method(sb_t, "<init>", "V", ())
    m_sb_app_s = d.add_method(sb_t, "append", sb_t, (str_t,))
    m_sb_app_i = d.add_method(sb_t, "append", sb_t, ("I",))
    m_sb_app_z = d.add_method(sb_t, "append", sb_t, ("Z",))
    m_sb_str = d.add_method(sb_t, "toString", str_t, ())
    m_thr_str = d.add_method(thr_t, "toString", str_t, ())
    m_print_st = d.add_method(thr_t, "printStackTrace", "V", (ps_t,))

    f_out = d.add_field(sys_t, "out", ps_t)
    f_err = d.add_field(sys_t, "err", ps_t)

    m_print_active = d.add_method(cls, "printActive", "V", (adapter_t, "I", str_t))
    m_print_status = d.add_method(cls, "printStatus", "V", (ctx_t, adapter_t))

    for s in [
        "com.android.shell",
        "ERR=NULL_ADAPTER",
        "ERR=UNKNOWN_CMD",
        "ERR=",
        "status",
        "probe",
        "connect",
        "disconnect",
        "set-active",
        "PKG=",
        "ADAPTER_STATE=",
        "ADAPTER_NAME=",
        "ACTIVE_A2DP",
        "ACTIVE_HFP",
        "ACTIVE_LEA",
        "=",
        "DEVICE=",
        "|",
        "RC=",
        "ACTIVE_RC=",
    ]:
        d.add_string(s)

    def code_print_active(ctx):
        # regs=7, ins=3 (v4=adapter, v5=profile, v6=tag), outs=2
        a = Asm(ctx)
        a.inv_virt(m_active_devs, 4, 5)
        a.move_res_obj(0)
        a.if_eqz(0, "done")
        a.inv_iface(m_list_iter, 0)
        a.move_res_obj(0)
        a.label("loop")
        a.inv_iface(m_hasnext, 0)
        a.move_res(1)
        a.if_eqz(1, "done")
        a.inv_iface(m_next, 0)
        a.move_res_obj(1)
        a.if_eqz(1, "loop")
        a.check_cast(1, dev_t)
        a.new_inst(2, sb_t)
        a.inv_direct(m_sb_init, 2)
        a.inv_virt(m_sb_app_s, 2, 6)
        a.const_str(3, "=")
        a.inv_virt(m_sb_app_s, 2, 3)
        a.inv_virt(m_dev_addr, 1)
        a.move_res_obj(3)
        a.inv_virt(m_sb_app_s, 2, 3)
        a.inv_virt(m_sb_str, 2)
        a.move_res_obj(2)
        a.sget_obj(3, f_out)
        a.inv_virt(m_println, 3, 2)
        a.goto16("loop")
        a.label("done")
        a.ret_void()
        return a.finish(), b""

    def code_print_status(ctx):
        # regs=7, ins=2 (v5=ctx, v6=adapter), outs=3
        a = Asm(ctx)
        # PKG=
        a.new_inst(0, sb_t)
        a.inv_direct(m_sb_init, 0)
        a.const_str(1, "PKG=")
        a.inv_virt(m_sb_app_s, 0, 1)
        a.inv_virt(m_get_pkg, 5)
        a.move_res_obj(1)
        a.inv_virt(m_sb_app_s, 0, 1)
        a.inv_virt(m_sb_str, 0)
        a.move_res_obj(0)
        a.sget_obj(1, f_out)
        a.inv_virt(m_println, 1, 0)

        # ADAPTER_STATE=
        a.new_inst(0, sb_t)
        a.inv_direct(m_sb_init, 0)
        a.const_str(1, "ADAPTER_STATE=")
        a.inv_virt(m_sb_app_s, 0, 1)
        a.inv_virt(m_state, 6)
        a.move_res(1)
        a.inv_virt(m_sb_app_i, 0, 1)
        a.inv_virt(m_sb_str, 0)
        a.move_res_obj(0)
        a.sget_obj(1, f_out)
        a.inv_virt(m_println, 1, 0)

        # ADAPTER_NAME=
        a.new_inst(0, sb_t)
        a.inv_direct(m_sb_init, 0)
        a.const_str(1, "ADAPTER_NAME=")
        a.inv_virt(m_sb_app_s, 0, 1)
        a.inv_virt(m_name, 6)
        a.move_res_obj(1)
        a.inv_virt(m_sb_app_s, 0, 1)
        a.inv_virt(m_sb_str, 0)
        a.move_res_obj(0)
        a.sget_obj(1, f_out)
        a.inv_virt(m_println, 1, 0)

        # Active devices: A2DP(2), HEADSET(1), LE_AUDIO(22)
        a.const_4(0, 2)
        a.const_str(1, "ACTIVE_A2DP")
        a.inv_static(m_print_active, 6, 0, 1)
        a.const_4(0, 1)
        a.const_str(1, "ACTIVE_HFP")
        a.inv_static(m_print_active, 6, 0, 1)
        a.const_16(0, 22)
        a.const_str(1, "ACTIVE_LEA")
        a.inv_static(m_print_active, 6, 0, 1)

        # Bonded devices
        a.inv_virt(m_bonded, 6)
        a.move_res_obj(0)
        a.if_eqz(0, "done")
        a.inv_iface(m_set_iter, 0)
        a.move_res_obj(0)
        a.label("loop")
        a.inv_iface(m_hasnext, 0)
        a.move_res(1)
        a.if_eqz(1, "done")
        a.inv_iface(m_next, 0)
        a.move_res_obj(1)
        a.check_cast(1, dev_t)

        a.new_inst(2, sb_t)
        a.inv_direct(m_sb_init, 2)
        a.const_str(3, "DEVICE=")
        a.inv_virt(m_sb_app_s, 2, 3)
        a.inv_virt(m_dev_addr, 1)
        a.move_res_obj(3)
        a.inv_virt(m_sb_app_s, 2, 3)
        a.const_str(3, "|")
        a.inv_virt(m_sb_app_s, 2, 3)
        a.inv_virt(m_dev_conn, 1)
        a.move_res(4)
        a.inv_virt(m_sb_app_z, 2, 4)
        a.inv_virt(m_sb_app_s, 2, 3)
        a.inv_virt(m_dev_bond, 1)
        a.move_res(4)
        a.inv_virt(m_sb_app_i, 2, 4)
        a.inv_virt(m_sb_app_s, 2, 3)
        a.inv_virt(m_dev_name, 1)
        a.move_res_obj(3)
        a.inv_virt(m_sb_app_s, 2, 3)
        a.inv_virt(m_sb_str, 2)
        a.move_res_obj(2)
        a.sget_obj(3, f_out)
        a.inv_virt(m_println, 3, 2)
        a.goto16("loop")

        a.label("done")
        a.ret_void()
        return a.finish(), b""

    def code_main(ctx):
        # regs=8, ins=1 (v7=args), outs=3
        a = Asm(ctx)
        try_start = a.uoff()
        a.inv_static(m_looper)
        a.inv_static(m_init_ml)
        a.inv_static(m_sys_main)
        a.move_res_obj(0)
        a.inv_virt(m_get_sys_ctx, 0)
        a.move_res_obj(0)
        a.const_str(1, "com.android.shell")
        a.const_4(2, 0)
        a.inv_virt(m_create_pkg_ctx, 0, 1, 2)
        a.move_res_obj(0)  # v0 = shell Context
        a.const_cls(1, bm_t)
        a.inv_virt(m_get_sys_svc, 0, 1)
        a.move_res_obj(1)
        a.if_eqz(1, "null_adapter")
        a.check_cast(1, bm_t)
        a.inv_virt(m_bm_adapter, 1)
        a.move_res_obj(1)  # v1 = BluetoothAdapter
        a.if_nez(1, "adapter_ok")

        a.label("null_adapter")
        a.sget_obj(2, f_out)
        a.const_str(3, "ERR=NULL_ADAPTER")
        a.inv_virt(m_println, 2, 3)
        a.const_4(2, 2)
        a.inv_static(m_exit, 2)
        a.ret_void()

        a.label("adapter_ok")
        a.array_len(2, 7)  # v2 = args.length
        a.const_str(3, "status")  # v3 = cmd
        a.if_eqz(2, "have_cmd")
        a.const_4(4, 0)
        a.aget_obj(3, 7, 4)

        a.label("have_cmd")
        # probe / status
        a.const_str(4, "status")
        a.inv_virt(m_str_eq, 4, 3)
        a.move_res(4)
        a.if_nez(4, "do_status")
        a.const_str(4, "probe")
        a.inv_virt(m_str_eq, 4, 3)
        a.move_res(4)
        a.if_eqz(4, "chk_connect")
        a.label("do_status")
        a.inv_static(m_print_status, 0, 1)
        a.goto16("finish")

        # connect <MAC>
        a.label("chk_connect")
        a.const_str(4, "connect")
        a.inv_virt(m_str_eq, 4, 3)
        a.move_res(4)
        a.if_eqz(4, "chk_disconnect")
        a.const_4(4, 2)
        a.if_lt(2, 4, "unknown")
        a.const_4(4, 1)
        a.aget_obj(4, 7, 4)  # MAC
        a.inv_virt(m_remote, 1, 4)
        a.move_res_obj(4)
        a.inv_virt(m_dev_connect, 4)
        a.move_res(4)
        a.new_inst(5, sb_t)
        a.inv_direct(m_sb_init, 5)
        a.const_str(6, "RC=")
        a.inv_virt(m_sb_app_s, 5, 6)
        a.inv_virt(m_sb_app_i, 5, 4)
        a.inv_virt(m_sb_str, 5)
        a.move_res_obj(5)
        a.sget_obj(6, f_out)
        a.inv_virt(m_println, 6, 5)
        a.goto16("finish")

        # disconnect <MAC>
        a.label("chk_disconnect")
        a.const_str(4, "disconnect")
        a.inv_virt(m_str_eq, 4, 3)
        a.move_res(4)
        a.if_eqz(4, "chk_active")
        a.const_4(4, 2)
        a.if_lt(2, 4, "unknown")
        a.const_4(4, 1)
        a.aget_obj(4, 7, 4)
        a.inv_virt(m_remote, 1, 4)
        a.move_res_obj(4)
        a.inv_virt(m_dev_disconnect, 4)
        a.move_res(4)
        a.new_inst(5, sb_t)
        a.inv_direct(m_sb_init, 5)
        a.const_str(6, "RC=")
        a.inv_virt(m_sb_app_s, 5, 6)
        a.inv_virt(m_sb_app_i, 5, 4)
        a.inv_virt(m_sb_str, 5)
        a.move_res_obj(5)
        a.sget_obj(6, f_out)
        a.inv_virt(m_println, 6, 5)
        a.goto16("finish")

        # set-active <MAC> [profiles=2]
        a.label("chk_active")
        a.const_str(4, "set-active")
        a.inv_virt(m_str_eq, 4, 3)
        a.move_res(4)
        a.if_eqz(4, "unknown")
        a.const_4(4, 2)
        a.if_lt(2, 4, "unknown")
        a.const_4(5, 2)  # default ACTIVE_DEVICE_ALL = 2
        a.const_4(4, 3)
        a.if_lt(2, 4, "active_call")
        a.const_4(4, 2)
        a.aget_obj(4, 7, 4)
        a.inv_static(m_parse_int, 4)
        a.move_res(5)
        a.label("active_call")
        a.const_4(4, 1)
        a.aget_obj(4, 7, 4)
        a.inv_virt(m_remote, 1, 4)
        a.move_res_obj(4)
        a.inv_virt(m_set_active, 1, 4, 5)
        a.move_res(4)
        a.new_inst(5, sb_t)
        a.inv_direct(m_sb_init, 5)
        a.const_str(6, "ACTIVE_RC=")
        a.inv_virt(m_sb_app_s, 5, 6)
        a.inv_virt(m_sb_app_z, 5, 4)
        a.inv_virt(m_sb_str, 5)
        a.move_res_obj(5)
        a.sget_obj(6, f_out)
        a.inv_virt(m_println, 6, 5)
        a.goto16("finish")

        a.label("unknown")
        a.sget_obj(2, f_out)
        a.const_str(3, "ERR=UNKNOWN_CMD")
        a.inv_virt(m_println, 2, 3)
        a.const_4(2, 2)
        a.inv_static(m_exit, 2)

        a.label("finish")
        try_end = a.uoff()
        a.ret_void()

        a.label("catch")
        catch_off = a.uoff()
        a.move_exc(0)
        a.new_inst(1, sb_t)
        a.inv_direct(m_sb_init, 1)
        a.const_str(2, "ERR=")
        a.inv_virt(m_sb_app_s, 1, 2)
        a.inv_virt(m_thr_str, 0)
        a.move_res_obj(2)
        a.inv_virt(m_sb_app_s, 1, 2)
        a.inv_virt(m_sb_str, 1)
        a.move_res_obj(1)
        a.sget_obj(2, f_out)
        a.inv_virt(m_println, 2, 1)
        a.sget_obj(2, f_err)
        a.inv_virt(m_print_st, 0, 2)
        a.const_4(1, 4)
        a.inv_static(m_exit, 1)
        a.ret_void()

        insns = a.finish()
        tries = struct.pack("<IHH", try_start, try_end - try_start, 1)
        handlers = uleb128(1) + uleb128(0) + uleb128(catch_off)
        return insns, tries + handlers

    return d.build(
        cls,
        obj,
        [
            {
                "name": "printActive",
                "ret": "V",
                "params": (adapter_t, "I", str_t),
                "direct": True,
                "access": 0x000A,  # PRIVATE STATIC
                "regs": 7,
                "ins": 3,
                "outs": 2,
                "tries_count": 0,
                "codegen": code_print_active,
            },
            {
                "name": "printStatus",
                "ret": "V",
                "params": (ctx_t, adapter_t),
                "direct": True,
                "access": 0x000A,  # PRIVATE STATIC
                "regs": 7,
                "ins": 2,
                "outs": 3,
                "tries_count": 0,
                "codegen": code_print_status,
            },
            {
                "name": "main",
                "ret": "V",
                "params": (str_arr,),
                "direct": True,
                "access": 0x0009,  # PUBLIC STATIC
                "regs": 8,
                "ins": 1,
                "outs": 3,
                "tries_count": 1,
                "codegen": code_main,
            },
        ],
    )


if __name__ == "__main__":
    dex_bytes = build_dex()
    out_path = Path(__file__).resolve().parent.parent / "src" / "android" / "yoinker_bt_bridge.dex"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(dex_bytes)
    sha = hashlib.sha256(dex_bytes).hexdigest()
    print(f"Generated {out_path} ({len(dex_bytes)} bytes, sha256={sha})")
