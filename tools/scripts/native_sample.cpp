// x64 Windows user-mode CPU sampler. Build in an x64 Developer Command Prompt:
// cl /nologo /EHsc /O2 /std:c++17 native_sample.cpp dbghelp.lib psapi.lib winmm.lib
// native_sample PID OUTPUT.tsv LOCAL_SYMBOL_DIRECTORY
// S = QPC seconds, thread ID, leaf PC followed by return addresses (hex).
// C = QPC seconds, cumulative process CPU seconds (includes worker threads).
// M = module base, image size (hex) and image path. Symbolize offline.
#define NOMINMAX
#include <windows.h>
#include <dbghelp.h>
#include <psapi.h>
#include <winternl.h>
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cwchar>
#include <map>
#include <random>
#include <vector>

static double seconds() {
    static auto frequency = [] { LARGE_INTEGER f; QueryPerformanceFrequency(&f); return f.QuadPart; }();
    LARGE_INTEGER now;
    QueryPerformanceCounter(&now);
    return static_cast<double>(now.QuadPart) / frequency;
}

static double file_seconds(FILETIME ft) {
    ULARGE_INTEGER t;
    t.LowPart = ft.dwLowDateTime;
    t.HighPart = ft.dwHighDateTime;
    return t.QuadPart * 1e-7;
}

// The scheduler snapshot selects only running threads in the requested PID.
// This excludes threads parked in the poll loop or waiting for a worker job.
static bool running_threads(DWORD pid, std::vector<BYTE>& buf, std::vector<DWORD>& tids) {
    using Query = NTSTATUS (NTAPI *)(SYSTEM_INFORMATION_CLASS, PVOID, ULONG, PULONG);
    static auto query = reinterpret_cast<Query>(GetProcAddress(GetModuleHandleW(L"ntdll.dll"), "NtQuerySystemInformation"));
    if (!query) return false;
    ULONG required = 0;
    NTSTATUS status;
    while ((status = query(SystemProcessInformation, buf.data(), static_cast<ULONG>(buf.size()), &required))
           == static_cast<NTSTATUS>(0xc0000004)) {
        buf.resize(std::max<size_t>(buf.size() * 2, required));
    }
    if (status < 0) return false;
    tids.clear();
    for (auto* pos = buf.data();;) {
        auto* proc = reinterpret_cast<SYSTEM_PROCESS_INFORMATION*>(pos);
        if (HandleToULong(proc->UniqueProcessId) == pid) {
            auto* threads = reinterpret_cast<SYSTEM_THREAD_INFORMATION*>(proc + 1);
            for (ULONG i = 0; i < proc->NumberOfThreads; ++i) {
                if (threads[i].ThreadState == 2) tids.push_back(HandleToULong(threads[i].ClientId.UniqueThread));
            }
            break;
        }
        if (!proc->NextEntryOffset) break;
        pos += proc->NextEntryOffset;
    }
    return true;
}

static unsigned sample_stack(HANDLE proc, DWORD pid, DWORD tid, DWORD64 (&pcs)[12]) {
    HANDLE thread = OpenThread(THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION | THREAD_SUSPEND_RESUME, FALSE, tid);
    if (!thread) return 0;
    unsigned count = 0;
    if (GetProcessIdOfThread(thread) == pid && SuspendThread(thread) != DWORD(-1)) {
        CONTEXT ctx = {};
        ctx.ContextFlags = CONTEXT_FULL;
        if (GetThreadContext(thread, &ctx)) {
            pcs[count++] = ctx.Rip;
            STACKFRAME64 frame = {};
            frame.AddrPC = {ctx.Rip, 0, AddrModeFlat};
            frame.AddrFrame = {ctx.Rbp, 0, AddrModeFlat};
            frame.AddrStack = {ctx.Rsp, 0, AddrModeFlat};
            for (unsigned step = 0; step < 12 && count < 12; ++step) {
                if (!StackWalk64(IMAGE_FILE_MACHINE_AMD64, proc, thread, &frame, &ctx, nullptr,
                                 SymFunctionTableAccess64, SymGetModuleBase64, nullptr) || !frame.AddrPC.Offset) break;
                if (step || frame.AddrPC.Offset != pcs[0]) pcs[count++] = frame.AddrPC.Offset;
            }
        }
        ResumeThread(thread);
    }
    CloseHandle(thread);
    return count;
}

static void modules(HANDLE proc, FILE* out, std::map<HMODULE, DWORD>& known) {
    std::vector<HMODULE> handles(256);
    DWORD size;
    if (!EnumProcessModules(proc, handles.data(), static_cast<DWORD>(handles.size() * sizeof(HMODULE)), &size)) return;
    if (size > handles.size() * sizeof(HMODULE)) {
        handles.resize(size / sizeof(HMODULE));
        if (!EnumProcessModules(proc, handles.data(), size, &size)) return;
    }
    bool changed = false;
    for (size_t i = 0; i < std::min<size_t>(size / sizeof(HMODULE), handles.size()); ++i) {
        HMODULE h = handles[i];
        if (known.count(h)) continue;
        MODULEINFO info = {};
        char path[32768];
        if (!GetModuleInformation(proc, h, &info, sizeof(info)) ||
            !GetModuleFileNameExA(proc, h, path, sizeof(path))) continue;
        known[h] = info.SizeOfImage;
        std::fprintf(out, "M\t%llx\t%lx\t%s\n", reinterpret_cast<DWORD64>(h), info.SizeOfImage, path);
        changed = true;
    }
    if (changed) SymRefreshModuleList(proc);
}

int wmain(int argc, wchar_t** argv) {
    if (argc != 4) return 2;
    DWORD pid = std::wcstoul(argv[1], nullptr, 10);
    HANDLE proc = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, FALSE, pid);
    if (!proc) return 1;
    FILE* out = _wfopen(argv[2], L"wb");
    if (!out) return 1;
    SymSetOptions(SYMOPT_DEFERRED_LOADS | SYMOPT_FAIL_CRITICAL_ERRORS | SYMOPT_NO_PROMPTS | SYMOPT_IGNORE_NT_SYMPATH);
    if (!SymInitializeW(proc, argv[3], TRUE)) return 1;
    std::vector<BYTE> buf(2 * 1024 * 1024);
    std::vector<DWORD> tids;
    std::map<HMODULE, DWORD> known;
    std::minstd_rand rng(62);
    double next_modules = 0, next_clock = 0;
    unsigned long long samples = 0;
    timeBeginPeriod(1);
    bool ok = true;
    while (WaitForSingleObject(proc, 0) == WAIT_TIMEOUT) {
        double now = seconds();
        if (now >= next_modules) {
            modules(proc, out, known);
            std::fflush(out);
            next_modules = now + 1;
        }
        if (now >= next_clock) {
            FILETIME created, ended, kernel, user;
            if (GetProcessTimes(proc, &created, &ended, &kernel, &user))
                std::fprintf(out, "C\t%.6f\t%.7f\n", now, file_seconds(kernel) + file_seconds(user));
            next_clock = now + 0.025;
        }
        if (!running_threads(pid, buf, tids)) { ok = false; break; }
        for (DWORD tid : tids) {
            DWORD64 pcs[12];
            unsigned n = sample_stack(proc, pid, tid, pcs);
            if (!n) continue;
            std::fprintf(out, "S\t%.6f\t%lu", now, tid);
            for (unsigned i = 0; i < n; ++i) std::fprintf(out, "\t%llx", pcs[i]);
            std::fputc('\n', out);
            ++samples;
        }
        Sleep(2 + rng() % 3);
    }
    timeEndPeriod(1);
    std::fprintf(stderr, "native_sample: %llu running-thread stacks\n", samples);
    SymCleanup(proc);
    CloseHandle(proc);
    std::fclose(out);
    return ok && samples ? 0 : 1;
}
