//! Section 59 M1 (`table.move` into an empty destination sizes its array part first, rn-std `STR_FAST` bit `TMOVEPRE`) and R1 (`table.remove(t)`
//! of a table without a metatable, bit `TPOP`): the script `tests/vm/tables_21_move_presize_pop.lua` is run in-process with `print` captured, with
//! both bits on and off, and its output compared with the reference interpreter's (checked in as `tests/data/s59_tlib.expected`, `...54`, made with `S59_COST = true`
//! prepended: the memory comparisons are on only here).
//! Detector of the mutants `tmove_presize_holes` and `tpop_meta_skip`.
#![cfg(feature = "trace")]

use rn_core::state::{LuaState, LUA_MULTRET};
use rn_core::status::Status;

const SCRIPT: &str = include_str!("../../../tests/vm/tables_21_move_presize_pop.lua");
#[cfg(not(rustynail_lua54))]
const EXPECTED: &str = include_str!("data/s59_tlib.expected");
#[cfg(rustynail_lua54)]
const EXPECTED: &str = include_str!("data/s59_tlib54.expected");

const PRE: &str = "S59_COST = true\nlocal __buf = {}\n\
local function print(...) local n = select('#', ...) local t = {} \
for i = 1, n do t[i] = tostring((select(i, ...))) end __buf[#__buf + 1] = table.concat(t, '\\t') end\n";
const POST: &str = "\nreturn table.concat(__buf, '\\n') .. '\\n'";

fn run(src: &str) -> String {
    let mut st: LuaState = rn_std::new_state_with_libs().expect("state");
    #[cfg(feature = "tr_mutants")]
    rn_jit::tr::mutants::apply_vm_mutants();
    let base = st.top();
    assert_eq!(
        st.load_buffer(src.as_bytes(), b"=s59", None),
        Status::Ok,
        "load"
    );
    let func = st.top() - 1;
    let status = st.pcall(func, LUA_MULTRET, 0);
    let v = st.get(func);
    assert_eq!(status, Status::Ok, "script failed: {v:?}");
    let s = String::from_utf8_lossy(v.as_string().expect("string result").as_bytes()).into_owned();
    st.set_top(base);
    s
}

#[test]
fn tlib_fast_paths_match_reference() {
    use rn_std::strfast::{mask, set_mask, TMOVEPRE, TPOP};
    let saved = mask();
    let want: Vec<&str> = EXPECTED.lines().collect();
    for m in [saved | TMOVEPRE | TPOP, saved & !(TMOVEPRE | TPOP)] {
        set_mask(m);
        let out = run(&format!("{PRE}{SCRIPT}{POST}"));
        let got: Vec<&str> = out.lines().collect();
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, w, "STR_FAST {m}: output line {}", i + 1);
        }
        assert_eq!(got.len(), want.len(), "STR_FAST {m}");
    }
    set_mask(saved);
}

/// 181AP `tconcat` (bit `TCONCAT`): `tests/vm/tables_22_concat_fast.lua` in-process, bit on and off, against the 5.5 / 5.4 references
/// (identical output). Detector of the mutants `tconcat_sep_skip` and `tconcat_hole_skip`.
#[test]
fn tconcat_fast_matches_reference() {
    use rn_std::strfast::{mask, set_mask, TCONCAT};
    const CSCRIPT: &str = include_str!("../../../tests/vm/tables_22_concat_fast.lua");
    const CEXPECTED: &str = include_str!("data/s181_concat.expected");
    let saved = mask();
    let want: Vec<&str> = CEXPECTED.lines().collect();
    for m in [saved | TCONCAT, saved & !TCONCAT] {
        set_mask(m);
        let out = run(&format!("{PRE}{CSCRIPT}{POST}"));
        let got: Vec<&str> = out.lines().collect();
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, w, "STR_FAST {m}: output line {}", i + 1);
        }
        assert_eq!(got.len(), want.len(), "STR_FAST {m}");
    }
    set_mask(saved);
}

fn init_jit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rn_jit::register_with_trace_pinned_off(rn_jit::Config::for_mode(rn_jit::Mode::On));
        rn_jit::tr::install_driver();
        #[cfg(feature = "tr_mutants")]
        rn_jit::tr::mutants::apply_vm_mutants();
    });
}

fn run_jit(src: &str, trace_on: bool, verify: bool) -> String {
    use rn_jit::tr::cache::{TrConfig, TrMode};
    init_jit();
    let mut st: LuaState = rn_std::new_state_with_libs().expect("state");
    let mut cfg = TrConfig::for_mode(if trace_on { TrMode::On } else { TrMode::Off });
    cfg.opts.verify = verify;
    rn_jit::rt::set_trace(&mut st, cfg);
    let base = st.top();
    assert_eq!(
        st.load_buffer(src.as_bytes(), b"=w5", None),
        Status::Ok,
        "load"
    );
    let func = st.top() - 1;
    let status = st.pcall(func, LUA_MULTRET, 0);
    let v = st.get(func);
    assert_eq!(status, Status::Ok, "script failed: {v:?}");
    let s = String::from_utf8_lossy(v.as_string().expect("string result").as_bytes()).into_owned();
    st.set_top(base);
    s
}

#[test]
fn wave5_tostring_sub1byte_and_poly_field() {
    let scripts = [
        // 1. tostring on strings (with & without __tostring), nil, booleans, ints, floats under GC stress
        r#"
        local out = {}
        local n = 0
        local vals = { "abc", "a long string that exceeds the short string limit of 40 bytes!", nil, true, false, 42, -3.5 }
        for i = 1, 2000 do
            local v = vals[(i % #vals) + 1]
            n = n + #tostring(v)
            if i == 1000 then collectgarbage("collect") end
        end
        out[#out + 1] = tostring(n)
        debug.setmetatable("", { __tostring = function(s) return "[" .. s .. "]" end })
        local m = 0
        for i = 1, 500 do
            m = m + #tostring("hi")
        end
        debug.setmetatable("", nil)
        out[#out + 1] = tostring(m)
        return table.concat(out, ",")
        "#,
        // 2. 1-byte string.sub(s, i, i) on short & long strings, out-of-range, negative, and GC stress
        r#"
        local s_short = "the quick brown fox jumps over"
        local s_long = "the quick brown fox jumps over the lazy dog and keeps going past forty bytes!"
        local sub = string.sub
        local acc = 0
        for i = 1, 4000 do
            local a = sub(s_short, (i % #s_short) + 1, (i % #s_short) + 1)
            local b = sub(s_long, (i % #s_long) + 1, (i % #s_long) + 1)
            local c = sub(s_short, 0, 0)
            local d = sub(s_short, -1, -1)
            local e = sub(s_short, #s_short + 5, #s_short + 5)
            local f = sub(s_long, #s_long + 2, #s_long + 2)
            acc = acc + #a + #b + #c + #d + #e + #f + string.byte(a) + string.byte(b)
            if i % 1000 == 0 then collectgarbage("step", 2) end
        end
        return tostring(acc)
        "#,
        // 3. Polymorphic Getfield/Setfield across 4+ layouts + dead-key nil slots under GC stress
        r#"
        local function make(k)
            if k == 0 then return { x = 1, y = 2 }
            elseif k == 1 then return { a = 1, x = 2, b = 3, c = 4 }
            elseif k == 2 then return { p = 1, q = 2, r = 3, s = 4, t = 5, u = 6, x = 3 }
            elseif k == 3 then return { m = 1, n = 2, o = 3, p = 4, q = 5, r = 6, s = 7, t = 8, x = 4 }
            else
                local z = { k1 = 1, k2 = 2, k3 = 3, x = 5, y = 6, z = 7 }
                z.x = nil
                return z
            end
        end
        local ts = {}
        for i = 1, 5 do ts[i] = make(i - 1) end
        local acc = 0
        for i = 1, 5000 do
            local t = ts[(i % 5) + 1]
            local v = t.x
            if v then
                acc = acc + v
                t.x = v + 1
            else
                acc = acc + 10
            end
            if i % 500 == 0 then
                ts[5].x = nil
                collectgarbage("step", 3)
            end
        end
        return tostring(acc)
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave5 script {idx} trace on mismatch");
        assert_eq!(got_ver, want, "wave5 script {idx} trace verify mismatch");
    }
}

#[test]
fn wave6_budhoist_and_cloop_lag1_swap() {
    let scripts = [
        // 1. Lag-1 constant-step swap loop (call_arg_ret shape), including early exit and edge counts
        r#"
        local function f(x) return x end
        local function run_swap(n, stop)
            local a = 0
            for i = 1, n do
                a = f(i)
                if i == stop then return a, i end
                a = f(i)
            end
            return a, n
        end
        local a1, i1 = run_swap(50000, -1)
        local a2, i2 = run_swap(50000, 12345)
        local a3, i3 = run_swap(0, -1)
        local a4, i4 = run_swap(1, -1)
        local a = 0
        for i = 1, 50000 do
            a = f(i)
            a = f(i)
        end
        return table.concat({a, a1, i1, a2, i2, a3, i3, a4, i4}, "|")
        "#,
        // 2. Lag-1 swap returning previous iteration's value (observed lag-1 value after loop and early exit)
        r#"
        local function run_lag(n, stop)
            local prev, cur = -1, 0
            for i = 1, n do
                prev, cur = cur, i + 1
                if i == stop then return prev, cur end
            end
            return prev, cur
        end
        local p1, c1 = run_lag(50000, -1)
        local p2, c2 = run_lag(50000, 7777)
        local p3, c3 = run_lag(1, -1)
        local p4, c4 = run_lag(0, -1)
        return table.concat({p1, c1, p2, c2, p3, c3, p4, c4}, "|")
        "#,
        // 3. Hoisted tonumber("123.45") loop (budhoist with pre-roll STRTO call) + early exit + zero trips
        r#"
        local function run_tonum(n, stop)
            local acc = 0.0
            for i = 1, n do
                acc = acc + tonumber("123.45")
                if i == stop then return acc, i end
            end
            return acc, n
        end
        local v1, n1 = run_tonum(20000, -1)
        local v2, n2 = run_tonum(20000, 4321)
        local v3, n3 = run_tonum(0, -1)
        local acc = 0.0
        for i = 1, 20000 do
            acc = acc + tonumber("123.45")
        end
        return string.format("%.2f|%.2f:%d|%.2f:%d|%.2f:%d", acc, v1, n1, v2, n2, v3, n3)
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave6 script {idx} trace on mismatch");
        assert_eq!(got_ver, want, "wave6 script {idx} trace verify mismatch");
    }
}

#[test]
fn wave9_e2n_budget_and_libd_entries() {
    let scripts = [
        // 1. Nested outer-linked loop exercising `e2n` budget pass-through (`type_entry_stable` shape).
        r#"
        local function run(t, n, m)
            local out = 0.0
            for i = 1, n do
                local a = 0.0
                for j = 1, m do
                    a = a + t[j] * 0.5
                end
                out = out + a
            end
            return out
        end
        local t = {}
        for j = 1, 50 do t[j] = (j % 9) * 0.25 end
        local total = 0.0
        for r = 1, 2000 do
            total = total + run(t, 20, 50)
        end
        return string.format("%.6f", total)
        "#,
        // 2. Dedicated `libd!` entries: `gmatch`, `gmatch_new`, `gmatch_end`, `ipairs_end`, `tostr`.
        r#"
        local words = {"alpha", "beta", "gamma", "delta"}
        local acc = 0
        local last = ""
        for i = 1, 2000 do
            local line = "Go North Fast Now " .. tostring(i) .. " " .. tostring(i * 0.5) .. " " .. tostring(i % 2 == 0) .. " " .. tostring(nil)
            local n = 0
            for w in line:lower():gmatch("%a+") do
                n = n + #w
                last = w
            end
            local s = 0
            for idx, v in ipairs(words) do
                s = s + idx * #v
            end
            acc = acc + n + s
        end
        return acc .. "|" .. last
        "#,
        // 3. Frame-link `e2n` budget pass-through with recursive/inner loop calls.
        r#"
        local function inner(t, m)
            local s = 0
            for j = 1, m do s = s + t[j] end
            return s
        end
        local t = {}
        for j = 1, 40 do t[j] = j end
        local total = 0
        for i = 1, 1500 do
            if i % 3 == 0 then
                total = total + inner(t, 40)
            else
                total = total + inner(t, 20)
            end
        end
        return tostring(total)
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave9 script {idx} trace on mismatch");
        assert_eq!(got_ver, want, "wave9 script {idx} trace verify mismatch");
    }
}

#[test]
fn wave10_slink3_and_long_patc() {
    let scripts = [
        // 1. Frameless `slink=3` carry-link + plain-link fallback (nested loop + outer loop).
        r#"
        local m = 40
        local t = {}
        for j = 1, m do t[j] = (j % 7) * 0.25 end
        local total = 0.0
        for r = 1, 2000 do
            local out = 0.0
            for i = 1, 10 do
                local a = 0.0
                for j = 1, m do a = a + t[j] * 0.5 end
                out = out + a
            end
            total = total + out
        end
        return string.format("%.6f", total)
        "#,
        // 2. Long (>48 byte) compiled pattern matching inside a traced loop (`log_analyzer` shape).
        r#"
        local pat = '^(%d+%.%d+%.%d+%.%d+) %S+ %S+ %[(%d+)/(%a+)/(%d+):(%d+):(%d+):(%d+) [^%]]+%] "(%u+) (%S+) HTTP/[%d%.]+" (%d+) (%d+) "([^"]*)" "([^"]*)"$'
        local line = '10.2.3.4 - - [12/May/2023:04:05:06 +0000] "GET /api/users HTTP/1.1" 200 1234 "-" "curl/7.88.1"'
        local bytes = 0
        local last = ""
        for i = 1, 2000 do
            local ip, d, mon, y, h, m, s, meth, url, st, b, ref, ag = line:match(pat)
            if ip then
                bytes = bytes + tonumber(b)
                last = meth .. ":" .. url .. ":" .. st .. ":" .. ag
            end
        end
        return bytes .. "|" .. last
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave10 script {idx} trace on mismatch");
        assert_eq!(got_ver, want, "wave10 script {idx} trace verify mismatch");
    }
}

#[test]
fn wave11_farr_int_nan_and_prelude_e2n() {
    let scripts = [
        // 1. Float-array ALOAD (dynamic index) with normal floats, real 0xFFFF_FFFF_FFFF_FFFF float,
        //    0/0 NaN, and a late nil hole (must keep exact IEEE-754 bits and guard out on nil).
        r#"
        local function hex(x)
            local s = string.pack("<d", x)
            local out = {}
            for i = 1, 8 do out[i] = string.format("%02x", string.byte(s, i)) end
            return table.concat(out)
        end
        local allones = string.unpack("<d", "\xff\xff\xff\xff\xff\xff\xff\xff")
        local qnan = 0.0 / 0.0
        local t = {}
        for i = 1, 32 do t[i] = (i % 5) * 0.5 + 0.25 end
        local function scan(a, n)
            local last = 0.0
            local sum = 0.0
            for i = 1, n do
                local v = a[i]
                if v == nil then
                    return "nil@" .. i
                end
                last = v
                if v == v then sum = sum + v end
            end
            return string.format("%.6f|%s", sum, hex(last))
        end
        local res = {}
        for r = 1, 300 do
            res[1] = scan(t, 32)
        end
        t[32] = allones
        for r = 1, 100 do
            res[2] = scan(t, 32)
        end
        t[32] = qnan
        for r = 1, 100 do
            res[3] = scan(t, 32)
        end
        t[17] = nil
        res[4] = scan(t, 32)
        return table.concat(res, ",")
        "#,
        // 2. Float-array ALOAD (constant index) with all-ones float, 0/0 NaN, and nil hole.
        r#"
        local function hex(x)
            local s = string.pack("<d", x)
            local out = {}
            for i = 1, 8 do out[i] = string.format("%02x", string.byte(s, i)) end
            return table.concat(out)
        end
        local allones = string.unpack("<d", "\xff\xff\xff\xff\xff\xff\xff\xff")
        local t = {}
        for i = 1, 16 do t[i] = i + 0.25 end
        local function read5(a)
            local v = a[5]
            if v == nil then return "nil" end
            return hex(v)
        end
        local a, b, c, d
        for r = 1, 400 do a = read5(t) end
        t[5] = allones
        for r = 1, 100 do b = read5(t) end
        t[5] = 0.0 / 0.0
        for r = 1, 100 do c = read5(t) end
        t[5] = nil
        d = read5(t)
        return a .. "|" .. b .. "|" .. c .. "|" .. d
        "#,
        // 3. Prelude-to-e2n loop (`type_entry` shape: `local a = 0` becomes float on iteration 1).
        r#"
        local function run(t, n, m)
            local out = 0.0
            for i = 1, n do
                local a = 0
                for j = 1, m do a = a + t[j] * 0.5 end
                out = out + a
            end
            return out
        end
        local m = 50
        local t = {}
        for j = 1, m do t[j] = (j % 9) * 0.25 end
        local total = 0.0
        for r = 1, 2000 do total = total + run(t, 20, m) end
        return string.format("%.6f", total)
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave11 script {idx} trace on mismatch");
        assert_eq!(got_ver, want, "wave11 script {idx} trace verify mismatch");
    }
}

#[test]
fn wave12_callf_pureb_pollclamp_and_floatfor() {
    let scripts: &[&str] = &[
        // 1. All 8 CALLN ops via direct SysV FP Op::CallF, including 2-arg register swap and NaN signs.
        r#"
        local function nan_tag(x)
            if x == x then return string.format("%.10g", x) end
            return string.format("%s", tostring(x))
        end
        local sin, cos, exp, log, floor, fmod = math.sin, math.cos, math.exp, math.log, math.floor, math.fmod
        local acc = 0.0
        for i = 1, 2500 do
            local x = 0.25 + (i % 17) * 0.1
            local y = 1.5 + (i % 5) * 0.25
            acc = acc + sin(x) + cos(x) + exp(x * 0.2) + log(y) + floor(x * 3.7)
                + (x ^ y) + (y ^ x) + (y % x) + fmod(y, x)
        end
        local z = 0.0 / 0.0
        local nz = -z
        return string.format("%.8f|%s|%s|%s", acc, nan_tag(sin(z)), nan_tag(cos(nz)), nan_tag(fmod(1.0, 0.0)))
        "#,
        // 2. 1-arg and 2-arg F_PUREB string.byte (positive in-bounds, OOB, negative index, long string).
        r#"
        local byte = string.byte
        local ss = "the quick brown fox jumps over 123 dog"
        local ls = string.rep("abcdefghij", 12)
        local acc = 0
        for i = 1, 2500 do
            local p = (i % 38) + 1
            acc = acc + byte(ss) + byte(ss, p) + byte(ls, (i % 120) + 1)
        end
        local oob = byte(ss, 99) or -1
        local neg = byte(ss, -1) or -1
        local neg_l = byte(ls, -3) or -1
        return string.format("%d|%d|%d|%d", acc, oob, neg, neg_l)
        "#,
        // 3. poll_clamp on float for loops (pos step, neg step, NaN limit, early break, >5000 refill).
        r#"
        local function fpos(n)
            local a = 0.0
            for x = 0.5, n, 0.5 do a = a + x end
            return a
        end
        local function fneg(n)
            local a = 0.0
            for x = n, 0.5, -0.5 do a = a + x end
            return a
        end
        local function fbreak(n)
            local a = 0.0
            for x = 1.0, n, 1.0 do
                a = a + x
                if x >= 25.0 then break end
            end
            return a
        end
        local function fnan()
            local a = 0.0
            for x = 1.0, 0.0/0.0, 1.0 do a = a + x end
            return a
        end
        local total = 0.0
        for r = 1, 200 do
            total = total + fpos(3000.0) + fneg(1000.0) + fbreak(5000.0)
        end
        return string.format("%.6f|%.1f", total, fnan())
        "#,
        // 4. poll_clamp on while loops (early exit and >5000 refill).
        r#"
        local function wloop(n)
            local i, s = 0, 0
            while i < n do
                i = i + 1
                s = s + (i & 7)
            end
            return s
        end
        local function wbreak(n)
            local i, s = 0.0, 0.0
            while i < n do
                i = i + 1.0
                s = s + i
                if i == 17.0 then break end
            end
            return s
        end
        local t = 0.0
        for r = 1, 200 do
            t = t + wloop(6000) + wbreak(6000.0)
        end
        return string.format("%.1f", t)
        "#,
        // 5. State::concat 2-string empty, short, and long (>40 bytes).
        r#"
        local out = 0
        local a = "hello_"
        local b = "world_1234567890"
        local long = string.rep("x", 50)
        for i = 1, 2500 do
            local s1 = a .. ""
            local s2 = "" .. b
            local s3 = a .. b
            local s4 = long .. b
            out = out + #s1 + #s2 + #s3 + #s4
        end
        return tostring(out)
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave12 script {idx} trace on mismatch");
        assert_eq!(got_ver, want, "wave12 script {idx} trace verify mismatch");
    }
}

#[test]
fn wave13_structural_gaps_match_reference() {
    let scripts = [
        // 1. Pillar 1: F_NOIDX float-array reduction (matching type_entry / type_entry_stable)
        //    including bailout on an integer slot and a nil hole.
        r#"
        local function sum_scaled(t, m)
            local a = 0.0
            for j = 1, m do
                a = a + t[j] * 0.5
            end
            return a
        end
        local t = {}
        for j = 1, 64 do t[j] = j * 1.25 end
        local s1 = 0.0
        for r = 1, 400 do s1 = s1 + sum_scaled(t, 64) end
        -- Force bailout on an integer entry mid-array.
        t[33] = 7
        local s2 = 0.0
        for r = 1, 200 do s2 = s2 + sum_scaled(t, 64) end
        -- Force bailout on a nil hole (handled via fallback/error check).
        local t2 = {}
        for j = 1, 64 do t2[j] = j * 0.5 end
        t2[17] = nil
        local ok = pcall(sum_scaled, t2, 64)
        return string.format("%.6f|%.6f|%s", s1, s2, tostring(ok))
        "#,
        // 2. Pillar 2A: os.clock() traces, stays monotonic, and is never CSE'd across two calls.
        r#"
        local clock = os.clock
        local ok_mono = true
        local diffs = 0
        local t0 = clock()
        local prev = t0
        for i = 1, 5000 do
            local a = clock()
            local b = clock()
            if a < prev or b < a then ok_mono = false end
            if b > a then diffs = diffs + 1 end
            prev = b
        end
        return string.format("%s|%s|%s", tostring(t0 >= 0), tostring(ok_mono), tostring(prev >= t0))
        "#,
        // 3. Pillar 2B: string.find plain across short, medium (32..63), and long (>63) haystacks.
        r#"
        local find = string.find
        local h_short = "abc def ghi"
        local h_mid = "the quick brown fox jumps over 42 dog"
        local h_long = string.rep("abcdefghij", 10) .. "TARGET_END"
        local acc = 0
        for i = 1, 2500 do
            local p1 = find(h_short, "def", 1, true)
            local p2 = find(h_mid, "jumps", 1, true)
            local p3 = find(h_mid, "nope", 1, true) or 0
            local p4 = find(h_long, "TARGET", 1, true)
            local p5 = find(h_long, "j", 1, true)
            local p6 = find(h_mid, "fox", 5, true)
            local p7 = find(h_mid, "dog", -5, true)
            acc = acc + p1 + p2 + p3 + p4 + p5 + p6 + p7
        end
        return tostring(acc)
        "#,
        // 4. Pillar 3: exact integer-counted float for pre-loop (step 1.0, 0.5, -1.0,
        //    -0.0 start, non-integer step 0.1, NaN limit, and chunk >5000 refill).
        r#"
        local function f_int_up(n)
            local s = 0.0
            for x = 1.0, n, 1.0 do s = s + x end
            return s
        end
        local function f_half_up(n)
            local s = 0.0
            for x = 0.5, n, 0.5 do s = s + x * 0.25 end
            return s
        end
        local function f_down(n)
            local s = 0.0
            for x = n, 1.0, -1.0 do s = s + x end
            return s
        end
        local function f_neg0(n)
            local s = 0.0
            for x = -0.0, n, 0.5 do s = s + x end
            return s
        end
        local function f_nonint(n)
            local s = 0.0
            for x = 0.0, n, 0.1 do s = s + x end
            return s
        end
        local function f_nan()
            local s = 0.0
            for x = 1.0, 0/0, 1.0 do s = s + x end
            return s
        end
        local a, b, c, d, e, g = 0.0, 0.0, 0.0, 0.0, 0.0, 0.0
        for r = 1, 200 do
            a = a + f_int_up(6000.0)
            b = b + f_half_up(500.0)
            c = c + f_down(1500.0)
            d = d + f_neg0(250.0)
            e = e + f_nonint(20.0)
            g = g + f_nan()
        end
        return string.format("%.6f|%.6f|%.6f|%.6f|%.10f|%.1f", a, b, c, d, e, g)
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave13 script {idx} trace on mismatch");
        assert_eq!(got_ver, want, "wave13 script {idx} trace verify mismatch");
    }
}

#[test]
fn wave14_high_roi_gaps_match_reference() {
    let scripts = [
        // 1. Pillar 2: bounded-while FP ping-pong loop (early FCMP exit, full k==20 exit,
        //    k already >= 20, negative initial k, and budget exhaustion across many reps).
        r#"
        local function pixel(cr, ci, k0, lim)
            local zr, zi, k = 0.0, 0.0, k0
            while k < lim and zr * zr + zi * zi < 4.0 do
                zr, zi = zr * zr - zi * zi + cr, 2.0 * zr * zi + ci
                k = k + 1
            end
            return k, zr, zi
        end
        local tot, s = 0, 0.0
        for r = 1, 200 do
            local ci = ((r % 32) - 16) / 16.0
            for x = 0, 31 do
                local k, zr, zi = pixel(-2.0 + x * 0.1, ci, 0, 20)
                tot = tot + k
                s = s + zr + zi
            end
            -- Odd start & already-done & negative start
            local k1 = pixel(-0.2, 0.1, 1, 20)
            local k2 = pixel(-0.2, 0.1, 20, 20)
            local k3 = pixel(-0.2, 0.1, -5, 20)
            tot = tot + k1 + k2 + k3
        end
        return string.format("%d|%.6f", tot, s)
        "#,
        // 2. Pillar 3: raw-byte strfn_core (lower/upper already-cased & mixed-case) +
        //    GmPlus::Alpha (`%a+`) and other gmatch classes.
        r#"
        local words = {
            "the quick brown fox jumps over 42 dog",
            "HELLO World 123 ABCdef",
            "already lowercase only",
            "UPPERCASE ONLY 999",
            "",
        }
        local acc = 0
        for r = 1, 1500 do
            local s = words[(r % #words) + 1]
            local lo = s:lower()
            local up = s:upper()
            acc = acc + #lo + #up
            for w in lo:gmatch("%a+") do
                acc = acc + #w
            end
            for w in s:gmatch("[^ ]+") do
                acc = acc + #w
            end
        end
        return tostring(acc)
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave14 script {idx} trace on mismatch");
        assert_eq!(got_ver, want, "wave14 script {idx} trace verify mismatch");
    }
}

#[test]
fn wave15_tset_tab_key_fast_matches_reference() {
    let scripts = [
        // 1. Fresh table keys inserted (empty mainposition slot), updated (hit), collided,
        //    rehashed across multiple hash sizes (1, 2, 4, 8, 16, 64, 256 nodes), and read back.
        r#"
        local nodes = {}
        for i = 1, 200 do nodes[i] = { id = i } end
        local seen = {}
        local hits = 0
        for r = 1, 40 do
            for i = 1, #nodes do
                local n = nodes[i]
                if seen[n] then hits = hits + 1 end
                seen[n] = true
            end
            if r % 10 == 0 then
                for i = 1, #nodes, 3 do
                    seen[nodes[i]] = false
                end
            end
        end
        local trues, falses = 0, 0
        for i = 1, #nodes do
            if seen[nodes[i]] == true then trues = trues + 1
            elseif seen[nodes[i]] == false then falses = falses + 1 end
        end
        return hits .. "|" .. trues .. "|" .. falses
        "#,
        // 2. Integer and float values keyed by tables, plus deletion (nil) and re-insertion.
        r#"
        local keys = {}
        for i = 1, 80 do keys[i] = { v = i } end
        local ti, tf = {}, {}
        for r = 1, 60 do
            for i = 1, #keys do
                local k = keys[i]
                ti[k] = i * 3 + r
                tf[k] = i * 0.25 + r * 0.5
            end
            if r % 15 == 0 then
                for i = 1, #keys, 4 do
                    ti[keys[i]] = nil
                end
            end
        end
        local si, sf = 0, 0.0
        for i = 1, #keys do
            if ti[keys[i]] then si = si + ti[keys[i]] end
            sf = sf + tf[keys[i]]
        end
        return string.format("%d|%.4f", si, sf)
        "#,
        // 3. Table-valued entries (falls back to barrier-safe helper) mixed with bool entries.
        r#"
        local keys = {}
        for i = 1, 40 do keys[i] = { i = i } end
        local m = {}
        for r = 1, 100 do
            for i = 1, #keys do
                local k = keys[i]
                if r % 2 == 0 then
                    m[k] = k
                else
                    m[k] = true
                end
            end
        end
        local c = 0
        for i = 1, #keys do if m[keys[i]] then c = c + 1 end end
        return tostring(c)
        "#,
    ];
    for (idx, src) in scripts.iter().enumerate() {
        let want = run_jit(src, false, false);
        let got_on = run_jit(src, true, false);
        let got_ver = run_jit(src, true, true);
        assert_eq!(got_on, want, "wave15 tset script {idx} trace on mismatch");
        assert_eq!(
            got_ver, want,
            "wave15 tset script {idx} trace verify mismatch"
        );
    }
}

#[test]
fn wave16_tbar_hoist_gc_free_loop() {
    // Stores strings and tables into a loop-invariant table across a GC-free loop body,
    // including a full GC before entering so the table starts black.
    let src = r#"
        local K = 256
        local src, dst = {}, {}
        for i = 1, K do
            src[i] = "str-" .. i .. "-payload"
            dst[i] = "init"
        end
        collectgarbage("collect")
        local acc = 0
        for r = 1, 200 do
            for i = 1, K do
                local s = src[i]
                dst[i] = s
                acc = acc + #s
            end
        end
        -- Also test table values stored into a black invariant table.
        local objs, ring = {}, {}
        for i = 1, 64 do objs[i] = { v = i }; ring[i] = {} end
        collectgarbage("collect")
        local sum = 0
        for r = 1, 200 do
            for i = 1, 64 do
                local o = objs[i]
                ring[i] = o
                sum = sum + o.v
            end
        end
        return acc .. "|" .. sum .. "|" .. #dst[K] .. "|" .. ring[64].v
    "#;
    let run_hoist = |verify: bool| -> String {
        use rn_jit::tr::cache::{TrConfig, TrMode};
        init_jit();
        let mut st: LuaState = rn_std::new_state_with_libs().expect("state");
        let mut cfg = TrConfig::for_mode(TrMode::On);
        cfg.opts.verify = verify;
        cfg.limits.tbardedupe = 3;
        rn_jit::rt::set_trace(&mut st, cfg);
        let base = st.top();
        assert_eq!(st.load_buffer(src.as_bytes(), b"=w16tb", None), Status::Ok);
        let func = st.top() - 1;
        let status = st.pcall(func, LUA_MULTRET, 0);
        let v = st.get(func);
        assert_eq!(status, Status::Ok, "wave16 tbar script failed: {v:?}");
        let s =
            String::from_utf8_lossy(v.as_string().expect("string result").as_bytes()).into_owned();
        st.set_top(base);
        s
    };
    let want = run_jit(src, false, false);
    let got_on = run_hoist(false);
    let got_ver = run_hoist(true);
    assert_eq!(got_on, want, "wave16 tbar hoist trace on mismatch");
    assert_eq!(got_ver, want, "wave16 tbar hoist trace verify mismatch");
}

#[test]
fn wave16_fastemit_alu_ord_cmp_check() {
    use rn_jit::tr::cache::{TrConfig, TrMode};
    init_jit();
    let src = r#"
        local function work(n)
            local a, b, c = 1, 2, 3
            for i = 1, n do
                a = a + i
                b = b - (i & 7)
                c = c * 3
                c = c | 5
                c = c ~ (i & 15)
                if a < 0 then a = a + 1 end
                if b <= -1000000 then b = 0 end
                if c > 1000000 then c = c & 1023 end
                if i >= n then break end
            end
            return a .. "|" .. b .. "|" .. c
        end
        return work(2000)
    "#;
    let want = run_jit(src, false, false);
    let mut st: LuaState = rn_std::new_state_with_libs().expect("state");
    let mut cfg = TrConfig::for_mode(TrMode::On);
    // Enable FE_CHECK (256) alongside FE_INT_ALU (512) and FE_ORD_CMP (1024).
    cfg.limits.fastemit = 255 | 256 | 512 | 1024;
    rn_jit::rt::set_trace(&mut st, cfg);
    let base = st.top();
    assert_eq!(st.load_buffer(src.as_bytes(), b"=w16fe", None), Status::Ok);
    let func = st.top() - 1;
    let status = st.pcall(func, LUA_MULTRET, 0);
    assert_eq!(status, Status::Ok);
    let v = st.get(func);
    let got = String::from_utf8_lossy(v.as_string().expect("string").as_bytes()).into_owned();
    st.set_top(base);
    assert_eq!(got, want, "wave16 fastemit check mismatch");
}
