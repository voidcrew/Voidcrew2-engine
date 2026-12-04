// Windows x64 PE unwind metadata is sufficient for a native walk without PDBs.
// Load module metadata and write trace records only while the VM is running.
#define NOMINMAX
#include <windows.h>
#include <tlhelp32.h>
#include <atomic>
#include <algorithm>
#include <cstdio>
#include <cstdint>
#include <vector>

struct Image {
    DWORD64 base, end;
    RUNTIME_FUNCTION* table;
    size_t entries;
};

static HANDLE worker, observer, timer;
static FILE* output;
static ULONG_PTR stack_low, stack_high;
static std::atomic<bool> stopping, initializing;
static std::atomic<double> world_time;

static LONGLONG counter() {
    LARGE_INTEGER value;
    QueryPerformanceCounter(&value);
    return value.QuadPart;
}

static std::vector<Image> images(std::vector<DWORD64>& reported) {
    std::vector<Image> result;
    HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, GetCurrentProcessId());
    if (snapshot == INVALID_HANDLE_VALUE) return result;
    MODULEENTRY32W mod = {};
    mod.dwSize = sizeof(mod);
    if (Module32FirstW(snapshot, &mod)) do {
        // Hold an ordinary loader reference just while inspecting the PE headers.
        HMODULE loaded;
        if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                                reinterpret_cast<const wchar_t*>(mod.modBaseAddr), &loaded)) continue;
        auto* base = reinterpret_cast<BYTE*>(loaded);
        const auto* dos = reinterpret_cast<IMAGE_DOS_HEADER*>(base);
        const auto* nt = reinterpret_cast<IMAGE_NT_HEADERS64*>(base + dos->e_lfanew);
        const auto& dir = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_EXCEPTION];
        DWORD64 start = reinterpret_cast<DWORD64>(base);
        result.push_back({start, start + mod.modBaseSize,
                          reinterpret_cast<RUNTIME_FUNCTION*>(base + dir.VirtualAddress),
                          dir.Size / sizeof(RUNTIME_FUNCTION)});
        if (std::find(reported.begin(), reported.end(), start) == reported.end()) {
            // The analyser uses the basename, which also avoids logging the user's DLL paths.
            char name[4 * MAX_PATH] = {};
            WideCharToMultiByte(CP_UTF8, 0, mod.szModule, -1, name, sizeof(name), nullptr, nullptr);
            std::fprintf(output, "M\t%llx\t%lx\t%s\n", start, mod.modBaseSize, name);
            reported.push_back(start);
        }
        FreeLibrary(loaded);
    } while (Module32NextW(snapshot, &mod));
    CloseHandle(snapshot);
    return result;
}

// No allocation, loader enumeration, symbol lookup or I/O in the suspended interval.
// Unknown dynamic code ends the walk. The exception guard covers a DLL unloaded
// after the module snapshot. A missing .pdata entry in a known image is a leaf.
static unsigned unwind(CONTEXT& ctx, const Image* modules, size_t count, DWORD64 (&pcs)[64]) {
    unsigned depth = 0;
    __try {
        while (ctx.Rip && depth < 64 && ctx.Rsp >= stack_low && ctx.Rsp < stack_high) {
            pcs[depth++] = ctx.Rip;
            const Image* image = nullptr;
            for (size_t i = 0; i < count; ++i) {
                if (ctx.Rip >= modules[i].base && ctx.Rip < modules[i].end) {
                    image = &modules[i];
                    break;
                }
            }
            if (!image) break;
            DWORD rva = static_cast<DWORD>(ctx.Rip - image->base);
            auto* end = image->table + image->entries;
            auto* entry = std::lower_bound(image->table, end, rva,
                [](const RUNTIME_FUNCTION& f, DWORD pc) { return f.EndAddress <= pc; });
            DWORD64 previous = ctx.Rsp;
            if (entry != end && entry->BeginAddress <= rva) {
                PVOID data;
                DWORD64 frame;
                RtlVirtualUnwind(UNW_FLAG_NHANDLER, image->base, ctx.Rip, entry, &ctx, &data, &frame, nullptr);
            } else {
                ctx.Rip = *reinterpret_cast<const DWORD64*>(ctx.Rsp);
                ctx.Rsp += sizeof(DWORD64);
            }
            if (ctx.Rsp <= previous) break;
        }
    } __except (EXCEPTION_EXECUTE_HANDLER) {}
    return depth;
}

extern "C" void rd_crash_thread(const char*, size_t);

static DWORD WINAPI observe(void*) {
    rd_crash_thread("native-sampler", sizeof("native-sampler") - 1);
    LARGE_INTEGER frequency;
    QueryPerformanceFrequency(&frequency);
    const auto start = counter();
    const auto step = frequency.QuadPart / 1000;
    auto next = start;
    auto refresh = start;
    std::vector<Image> modules;
    std::vector<DWORD64> reported;
    double last_time = -1;
    int last_init = -1;
    unsigned samples = 0;
    const DWORD tid = GetThreadId(worker);
    while (!stopping.load(std::memory_order_relaxed)) {
        auto now = counter();
        if (now >= refresh) {
            auto current = images(reported);
            if (!current.empty()) modules.swap(current);
            refresh = now + frequency.QuadPart;
            std::fflush(output);
        }
        CONTEXT ctx = {};
        ctx.ContextFlags = CONTEXT_FULL;
        DWORD64 pcs[64];
        unsigned depth = 0;
        auto before = counter();
        if (SuspendThread(worker) == DWORD(-1)) break;
        if (GetThreadContext(worker, &ctx)) depth = unwind(ctx, modules.data(), modules.size(), pcs);
        auto time = world_time.load(std::memory_order_relaxed);
        int init = initializing.load(std::memory_order_relaxed);
        ResumeThread(worker);
        auto after = counter();
        if (time != last_time || init != last_init) {
            std::fprintf(output, "T\t%.17g\t%d\n", time, init);
            last_time = time;
            last_init = init;
        }
        if (depth) {
            std::fprintf(output, "S\t%.6f\t%lu", double(before-start) / frequency.QuadPart, tid);
            for (unsigned i = 0; i < depth; ++i) std::fprintf(output, "\t%llx", pcs[i]);
            std::fprintf(output, "\nP\t%.2f\n", double(after-before) * 1e6 / frequency.QuadPart);
            ++samples;
        } else {
            std::fputs("E\tcontext\n", output);
        }
        next += step;
        now = counter();
        if (next <= now) next += ((now-next) / step + 1) * step;
        LARGE_INTEGER delay;
        delay.QuadPart = -std::max<LONGLONG>(1, (next-now) * 10000000 / frequency.QuadPart);
        if (!SetWaitableTimer(timer, &delay, 0, nullptr, nullptr, FALSE)) break;
        WaitForSingleObject(timer, INFINITE);
    }
    std::fprintf(output, "F\t%u\n", samples);
    std::fflush(output);
    return 0;
}

extern "C" bool rd_samples_start(const wchar_t* path) {
    output = _wfopen(path, L"wb");
    if (!output) return false;
    GetCurrentThreadStackLimits(&stack_low, &stack_high);
    // The committed low limit can move as deeply nested DM calls grow the stack.
    MEMORY_BASIC_INFORMATION region = {};
    if (VirtualQuery(&region, &region, sizeof(region))) {
        stack_low = reinterpret_cast<ULONG_PTR>(region.AllocationBase);
    }
    stopping.store(false, std::memory_order_relaxed);
    initializing.store(false, std::memory_order_relaxed);
    world_time.store(0, std::memory_order_relaxed);
    worker = OpenThread(THREAD_GET_CONTEXT | THREAD_QUERY_LIMITED_INFORMATION | THREAD_SUSPEND_RESUME,
                        FALSE, GetCurrentThreadId());
    timer = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
    if (timer && worker) observer = CreateThread(nullptr, 0, observe, nullptr, 0, nullptr);
    if (observer) return true;
    if (timer) CloseHandle(timer);
    if (worker) CloseHandle(worker);
    std::fclose(output);
    return false;
}

extern "C" void rd_samples_time(double wt) { world_time.store(wt, std::memory_order_relaxed); }
extern "C" void rd_samples_init(bool active) { initializing.store(active, std::memory_order_relaxed); }
extern "C" void rd_samples_stop() {
    stopping.store(true, std::memory_order_relaxed);
    WaitForSingleObject(observer, INFINITE);
    CloseHandle(observer);
    CloseHandle(timer);
    CloseHandle(worker);
    std::fclose(output);
}
