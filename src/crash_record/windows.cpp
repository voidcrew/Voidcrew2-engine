// Crash path: pre-opened OS handles, bounded stack buffers, no heap, stdio,
// symbol engine or VM borrow. Keep this usable when the fault is in a DLL.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#define PSAPI_VERSION 2
#include <windows.h>
#include <psapi.h>
#include <intrin.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

extern "C" const char* rd_crash_vm(uint64_t*, uint32_t*, size_t*);

static HANDLE file_handle, stderr_handle;
static bool installed;
static volatile LONG exit_recorded;
static __declspec(thread) const char* role = "unregistered/native";
static __declspec(thread) size_t role_size = sizeof("unregistered/native") - 1;
static __declspec(thread) bool reporting_fatal;

// Reserve the last byte for a newline. Untrusted names and reasons cannot
// forge another line, and a truncated name leaves the preceding fields intact.
struct Line {
    char bytes[1536];
    size_t used;

    void text(const char* s, size_t n) {
        for (size_t i = 0; i < n && used < sizeof(bytes) - 1; ++i) {
            unsigned char c = s[i];
            bytes[used++] = c < 32 || c == 127 ? '?' : static_cast<char>(c);
        }
    }
    void text(const char* s) { text(s, strlen(s)); }
    void number(uint64_t value, unsigned base = 10) {
        char tmp[24];
        size_t n = 0;
        do {
            tmp[n++] = "0123456789abcdef"[value % base];
            value /= base;
        } while (value);
        while (n) text(&tmp[--n], 1);
    }
    void hex(uint64_t value) { text("0x"); number(value, 16); }
    void field(const char* name, uint64_t value) { text(name); number(value); }
    void send() {
        bytes[used++] = '\n';
        HANDLE sinks[] = {file_handle, stderr_handle};
        for (HANDLE sink : sinks) {
            if (!sink || sink == INVALID_HANDLE_VALUE) continue;
            DWORD written = 0;
            WriteFile(sink, bytes, static_cast<DWORD>(used), &written, nullptr);
        }
    }
};

static void prefix(Line& line, const char* kind, size_t size) {
    FILETIME now;
    GetSystemTimeAsFileTime(&now);
    line.text("[rustyond-exit] event=");
    line.text(kind, size);
    line.field(" utc_filetime=", (static_cast<uint64_t>(now.dwHighDateTime) << 32) | now.dwLowDateTime);
    line.field(" pid=", GetCurrentProcessId());
    line.field(" tid=", GetCurrentThreadId());
    line.text(" role=");
    line.text(role, role_size);
}

static void vm(Line& line) {
    uint64_t tick;
    uint32_t proc;
    size_t len;
    const char* name = rd_crash_vm(&tick, &proc, &len);
    line.text(" tick=");
    if (tick == UINT64_MAX) line.text("<startup>"); else line.number(tick);
    if (proc != UINT32_MAX) line.field(" proc_id=", proc);
    line.text(" proc=");
    line.text(name, len < 384 ? len : 384);
}

// Query the memory mapping without acquiring the DLL loader lock. A worker
// may have crashed inside DllMain. Keep only the basename, base and offset.
static void module(Line& line, uintptr_t pc) {
    MEMORY_BASIC_INFORMATION mem;
    line.text(" module=");
    if (!pc || !VirtualQuery(reinterpret_cast<void*>(pc), &mem, sizeof(mem)) || mem.Type != MEM_IMAGE) {
        line.text("<unmapped>");
        return;
    }
    wchar_t path[1024];
    DWORD n = K32GetMappedFileNameW(GetCurrentProcess(), mem.AllocationBase, path, 1024);
    if (n && n < 1024) {
        DWORD start = n;
        while (start && path[start - 1] != L'\\' && path[start - 1] != L'/') --start;
        char utf8[512];
        int len = WideCharToMultiByte(CP_UTF8, 0, path + start, n - start, utf8, sizeof(utf8), nullptr, nullptr);
        if (len) line.text(utf8, len); else line.text("<name unavailable>");
    } else {
        line.text("<name unavailable>");
    }
    auto base = reinterpret_cast<uintptr_t>(mem.AllocationBase);
    line.text(" base="); line.hex(base);
    line.text(" rva="); line.hex(pc - base);
}

static void frame(unsigned index, uintptr_t pc) {
    Line line = {};
    line.text("[rustyond-exit] native_frame=");
    line.number(index);
    line.field(" tid=", GetCurrentThreadId());
    line.text(" pc="); line.hex(pc);
    module(line, pc);
    line.send();
}

// Start with the supplied fault context, not with the stack of the filter.
// Broken metadata, a damaged stack, or a foreign leaf may end the walk.
static void native_stack(CONTEXT* start) {
#if defined(_M_X64)
    CONTEXT ctx = *start;
    ULONG_PTR low, high;
    GetCurrentThreadStackLimits(&low, &high);
    __try {
        for (unsigned i = 0; i < 32 && ctx.Rip; ++i) {
            frame(i, static_cast<uintptr_t>(ctx.Rip));
            if (ctx.Rsp < low || ctx.Rsp > high - sizeof(DWORD64) || ctx.Rsp % sizeof(DWORD64)) break;
            DWORD64 base, previous = ctx.Rsp;
            auto entry = RtlLookupFunctionEntry(ctx.Rip, &base, nullptr);
            if (entry) {
                void* data;
                DWORD64 establisher;
                RtlVirtualUnwind(UNW_FLAG_NHANDLER, base, ctx.Rip, entry, &ctx, &data, &establisher, nullptr);
            } else {
                ctx.Rip = *reinterpret_cast<const DWORD64*>(ctx.Rsp);
                ctx.Rsp += sizeof(DWORD64);
            }
            if (ctx.Rsp <= previous) break;
        }
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        // Frames already written, including the fault site, remain usable.
    }
#else
    // On targets without an x64 unwind table, report the handler stack too.
    (void)start;
    void* pcs[32];
    USHORT n = CaptureStackBackTrace(0, 32, pcs, nullptr);
    for (USHORT i = 0; i < n; ++i) frame(i, reinterpret_cast<uintptr_t>(pcs[i]));
#endif
}

static void fault(const char* kind, DWORD code, const void* address, CONTEXT* ctx,
                  EXCEPTION_RECORD* record) {
    if (reporting_fatal) return;
    reporting_fatal = true;
    Line line = {};
    prefix(line, kind, strlen(kind));
    line.text(" code="); line.hex(code);
    line.text(" address="); line.hex(reinterpret_cast<uintptr_t>(address));
    if (record && (code == EXCEPTION_ACCESS_VIOLATION || code == EXCEPTION_IN_PAGE_ERROR)
            && record->NumberParameters >= 2) {
        line.text(" access=");
        switch (record->ExceptionInformation[0]) {
            case 0: line.text("read"); break;
            case 1: line.text("write"); break;
            case 8: line.text("execute"); break;
            default: line.number(record->ExceptionInformation[0]); break;
        }
        line.text(" target="); line.hex(record->ExceptionInformation[1]);
    }
    vm(line);
    module(line, reinterpret_cast<uintptr_t>(address));
    line.send();
    if (ctx) native_stack(ctx);
    reporting_fatal = false;
}

static LONG WINAPI unhandled(EXCEPTION_POINTERS* info) {
    auto record = info->ExceptionRecord;
    fault("unhandled-exception", record->ExceptionCode, record->ExceptionAddress, info->ContextRecord, record);
    TerminateProcess(GetCurrentProcess(), record->ExceptionCode ? record->ExceptionCode : 1);
    return EXCEPTION_EXECUTE_HANDLER;
}

static LONG WINAPI first_chance(EXCEPTION_POINTERS* info) {
    // Rust's earlier stack-overflow reporter can fast-fail during first-chance
    // dispatch. Observe the overflow before it, but do not swallow exceptions
    // or kill a thread that has a legitimate SEH recovery boundary.
    auto record = info->ExceptionRecord;
    if (record->ExceptionCode == EXCEPTION_STACK_OVERFLOW) {
        fault("stack-overflow-first-chance", record->ExceptionCode, record->ExceptionAddress, info->ContextRecord, record);
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

static void crt_fatal(const char* kind, const void* caller) {
    // A signal has no exception address. Record the calling CRT instruction
    // and unwind all the way through the DLL that requested the abort.
    CONTEXT ctx;
    RtlCaptureContext(&ctx);
    constexpr DWORD fatal_app_exit = 0x40000015;
    fault(kind, fatal_app_exit, caller, &ctx, nullptr);
    TerminateProcess(GetCurrentProcess(), fatal_app_exit);
}

static void __cdecl on_abort(int) { crt_fatal("SIGABRT", _ReturnAddress()); }
static void __cdecl on_purecall() { crt_fatal("CRT-purecall", _ReturnAddress()); }
static void __cdecl on_invalid(const wchar_t*, const wchar_t*, const wchar_t*, unsigned, uintptr_t) {
    crt_fatal("CRT-invalid-parameter", _ReturnAddress());
}

extern "C" void rd_crash_event(const char* kind, size_t size, int code,
                               const char* reason, size_t reason_len, int stack) {
    if (size == 4 && memcmp(kind, "exit", 4) == 0) InterlockedExchange(&exit_recorded, 1);
    Line line = {};
    prefix(line, kind, size);
    line.text(" code=");
    if (code < 0) line.text("-");
    line.number(code < 0 ? -static_cast<int64_t>(code) : code);
    vm(line);
    line.text(" reason="); line.text(reason, reason_len);
    line.send();
    if (stack) {
        CONTEXT ctx;
        RtlCaptureContext(&ctx);
        native_stack(&ctx);
    }
}

static void __cdecl on_crt_exit() {
    if (!InterlockedCompareExchange(&exit_recorded, 0, 0)) {
        // atexit receives no status; do not claim this is a successful exit.
        Line line = {};
        prefix(line, "CRT-exit", 8);
        line.text(" code=<unavailable>");
        vm(line);
        line.text(" reason=CRT exit outside engine completion");
        line.send();
    }
}

extern "C" void rd_crash_install(HANDLE file) {
    file_handle = file;
    stderr_handle = GetStdHandle(STD_ERROR_HANDLE);
    installed = true;
    SetUnhandledExceptionFilter(unhandled);
    AddVectoredExceptionHandler(1, first_chance);
    signal(SIGABRT, on_abort);
    if (!_get_purecall_handler()) _set_purecall_handler(on_purecall);
    if (!_get_invalid_parameter_handler()) _set_invalid_parameter_handler(on_invalid);
    atexit(on_crt_exit);
}

extern "C" void rd_crash_thread(const char* name, size_t len) {
    role = name;
    role_size = len;
    if (installed) {
        ULONG reserve = 64 * 1024;
        SetThreadStackGuarantee(&reserve);
    }
}
