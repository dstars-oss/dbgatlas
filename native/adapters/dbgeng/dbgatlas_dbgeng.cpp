#define NOMINMAX
#include "dbgatlas_dbgeng.h"

#ifdef _WIN32
#include <Windows.h>
#include <DbgEng.h>
#endif

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <deque>
#include <cstdio>
#include <cstring>
#include <exception>
#include <filesystem>
#include <mutex>
#include <memory>
#include <new>
#include <string>
#include <thread>
#include <vector>

namespace {

thread_local std::string g_last_error;

struct ViewOwner {
    virtual ~ViewOwner() = default;
};

struct BufferOwner final : ViewOwner {
    std::vector<char> bytes;
};

#ifdef _WIN32

using DebugCreateFn = HRESULT(WINAPI*)(REFIID, void**);

std::mutex g_runtime_mutex;
HMODULE g_dbgeng_module = nullptr;
DebugCreateFn g_debug_create = nullptr;
std::wstring g_dbgeng_loaded_path;

int32_t fail(DA_DbgEngStatus status, std::string message) noexcept;

template <typename T>
class ComPtr final {
public:
    ComPtr() = default;
    ~ComPtr() {
        reset();
    }

    ComPtr(const ComPtr&) = delete;
    ComPtr& operator=(const ComPtr&) = delete;

    ComPtr(ComPtr&& other) noexcept : ptr_(other.ptr_) {
        other.ptr_ = nullptr;
    }

    ComPtr& operator=(ComPtr&& other) noexcept {
        if (this != &other) {
            reset();
            ptr_ = other.ptr_;
            other.ptr_ = nullptr;
        }
        return *this;
    }

    T* get() const noexcept {
        return ptr_;
    }

    T** put() noexcept {
        reset();
        return &ptr_;
    }

    T* operator->() const noexcept {
        return ptr_;
    }

    explicit operator bool() const noexcept {
        return ptr_ != nullptr;
    }

    void reset() noexcept {
        if (ptr_ != nullptr) {
            ptr_->Release();
            ptr_ = nullptr;
        }
    }

private:
    T* ptr_ = nullptr;
};

class CapturingOutputCallbacks final : public IDebugOutputCallbacks {
public:
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void** object) override {
        if (object == nullptr) {
            return E_POINTER;
        }
        if (iid == __uuidof(IUnknown) || iid == __uuidof(IDebugOutputCallbacks)) {
            *object = static_cast<IDebugOutputCallbacks*>(this);
            AddRef();
            return S_OK;
        }
        *object = nullptr;
        return E_NOINTERFACE;
    }

    ULONG STDMETHODCALLTYPE AddRef() override {
        return InterlockedIncrement(&refs_);
    }

    ULONG STDMETHODCALLTYPE Release() override {
        const auto refs = InterlockedDecrement(&refs_);
        return static_cast<ULONG>(refs);
    }

    HRESULT STDMETHODCALLTYPE Output(ULONG, PCSTR text) override {
        if (text != nullptr) {
            output_ += text;
        }
        return S_OK;
    }

    const std::string& output() const noexcept {
        return output_;
    }

    void clear() {
        output_.clear();
    }

private:
    volatile LONG refs_ = 1;
    std::string output_;
};

class FileOutputCallbacks final : public IDebugOutputCallbacks {
public:
    FileOutputCallbacks(HANDLE file, size_t preview_limit)
        : file_(file), preview_limit_(preview_limit) {}

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void** object) override {
        if (object == nullptr) return E_POINTER;
        if (iid == __uuidof(IUnknown) || iid == __uuidof(IDebugOutputCallbacks)) {
            *object = static_cast<IDebugOutputCallbacks*>(this);
            AddRef();
            return S_OK;
        }
        *object = nullptr;
        return E_NOINTERFACE;
    }

    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&refs_); }
    ULONG STDMETHODCALLTYPE Release() override {
        return static_cast<ULONG>(InterlockedDecrement(&refs_));
    }

    HRESULT STDMETHODCALLTYPE Output(ULONG, PCSTR text) override {
        if (text == nullptr || error_ != ERROR_SUCCESS) return error_ == ERROR_SUCCESS ? S_OK : E_FAIL;
        const size_t len = std::strlen(text);
        size_t written_total = 0;
        while (written_total < len) {
            const DWORD chunk = static_cast<DWORD>(std::min<size_t>(len - written_total, MAXDWORD));
            DWORD written = 0;
            if (!WriteFile(file_, text + written_total, chunk, &written, nullptr) || written != chunk) {
                error_ = GetLastError();
                if (error_ == ERROR_SUCCESS) error_ = ERROR_WRITE_FAULT;
                return E_FAIL;
            }
            written_total += written;
        }
        full_byte_len_ += static_cast<uint64_t>(len);
        if (preview_.size() < preview_limit_) {
            preview_.append(text, std::min(len, preview_limit_ - preview_.size()));
        }
        return S_OK;
    }

    const std::string& preview() const noexcept { return preview_; }
    uint64_t full_byte_len() const noexcept { return full_byte_len_; }
    DWORD error() const noexcept { return error_; }

private:
    volatile LONG refs_ = 1;
    HANDLE file_ = INVALID_HANDLE_VALUE;
    size_t preview_limit_ = 0;
    std::string preview_;
    uint64_t full_byte_len_ = 0;
    DWORD error_ = ERROR_SUCCESS;
};

std::string utf8_safe_preview(const std::string& preview) {
    size_t size = preview.size();
    while (size > 0) {
        if (MultiByteToWideChar(
                CP_UTF8,
                MB_ERR_INVALID_CHARS,
                preview.data(),
                static_cast<int>(size),
                nullptr,
                0) > 0) {
            return preview.substr(0, size);
        }
        --size;
    }
    return {};
}

class BreakingEventCallbacks final : public DebugBaseEventCallbacks {
public:
    ULONG STDMETHODCALLTYPE AddRef() override {
        return InterlockedIncrement(&refs_);
    }

    ULONG STDMETHODCALLTYPE Release() override {
        const auto refs = InterlockedDecrement(&refs_);
        return static_cast<ULONG>(refs);
    }

    HRESULT STDMETHODCALLTYPE GetInterestMask(PULONG mask) override {
        if (mask == nullptr) {
            return E_POINTER;
        }
        *mask = DEBUG_EVENT_CREATE_PROCESS | DEBUG_EVENT_EXCEPTION | DEBUG_EVENT_BREAKPOINT;
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE Breakpoint(PDEBUG_BREAKPOINT bp) override {
        UNREFERENCED_PARAMETER(bp);
        return DEBUG_STATUS_BREAK;
    }

    HRESULT STDMETHODCALLTYPE Exception(PEXCEPTION_RECORD64 exception, ULONG first_chance) override {
        UNREFERENCED_PARAMETER(exception);
        UNREFERENCED_PARAMETER(first_chance);
        return DEBUG_STATUS_BREAK;
    }

    HRESULT STDMETHODCALLTYPE CreateProcess(
        ULONG64 image_file_handle,
        ULONG64 handle,
        ULONG64 base_offset,
        ULONG module_size,
        PCSTR module_name,
        PCSTR image_name,
        ULONG check_sum,
        ULONG time_date_stamp,
        ULONG64 initial_thread_handle,
        ULONG64 thread_data_offset,
        ULONG64 start_offset) override {
        UNREFERENCED_PARAMETER(image_file_handle);
        UNREFERENCED_PARAMETER(handle);
        UNREFERENCED_PARAMETER(base_offset);
        UNREFERENCED_PARAMETER(module_size);
        UNREFERENCED_PARAMETER(module_name);
        UNREFERENCED_PARAMETER(image_name);
        UNREFERENCED_PARAMETER(check_sum);
        UNREFERENCED_PARAMETER(time_date_stamp);
        UNREFERENCED_PARAMETER(initial_thread_handle);
        UNREFERENCED_PARAMETER(thread_data_offset);
        UNREFERENCED_PARAMETER(start_offset);
        return DEBUG_STATUS_BREAK;
    }

private:
    volatile LONG refs_ = 1;
};

#include "interaction.h"

struct DebugInputHandle {
    using CompareHandles = BOOL (WINAPI*)(HANDLE, HANDLE);
    CompareHandles compare = nullptr;
    HANDLE reference = nullptr;
    HANDLE engine = nullptr;

    bool open(HANDLE source) {
        const auto kernel = GetModuleHandleW(L"kernelbase.dll");
        if (!kernel) return false;
        compare = reinterpret_cast<CompareHandles>(GetProcAddress(kernel, "CompareObjectHandles"));
        if (!compare) return false;
        const auto self = GetCurrentProcess();
        return DuplicateHandle(self, source, self, &reference, 0, FALSE, DUPLICATE_SAME_ACCESS) &&
            DuplicateHandle(self, reference, self, &engine, 0, FALSE, DUPLICATE_SAME_ACCESS);
    }

    ~DebugInputHandle() {
        // DbgEng can release its handle during teardown. The reference
        // guards against closing a recycled handle value.
        if (engine && reference && compare(engine, reference)) CloseHandle(engine);
        if (reference) CloseHandle(reference);
    }
};

struct DbgEngSession final {
    DebugInputHandle input_file;
    ComPtr<IDebugClient> client;
    ComPtr<IDebugControl> control;
    ComPtr<IDebugSymbols> symbols;
    ComPtr<IDebugDataSpaces> data_spaces;
    bool detach_processes_on_close = false;
    bool unpublished_launch = false;
    bool kdnet = false;
    std::shared_ptr<InteractionState> interaction;
    std::unique_ptr<SessionEventCallbacks> events;
    std::unique_ptr<SessionOutputCallbacks> output;
    std::unique_ptr<SessionInputCallbacks> input;

    void disable_interaction() {
        if (interaction) {
            std::lock_guard lock(interaction->control_mutex);
            interaction->control = nullptr;
            interaction->activity = 0;
        }
        if (client && interaction) {
            client->SetEventCallbacks(nullptr);
            client->SetOutputCallbacks(nullptr);
            client->SetInputCallbacks(nullptr);
        }
    }

    ~DbgEngSession() {
        disable_interaction();
        if (client) {
            if (unpublished_launch) client->TerminateProcesses();
            if (detach_processes_on_close) {
                client->DetachProcesses();
            }
            client->EndSession(kdnet ? DEBUG_END_ACTIVE_DETACH : DEBUG_END_PASSIVE);
        }
    }
};

std::string wide_to_utf8(const std::wstring& text);

std::string hresult_message(HRESULT hr) {
    wchar_t buffer[256] = {};
    const auto written = FormatMessageW(
        FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
        nullptr,
        static_cast<DWORD>(hr),
        MAKELANGID(LANG_NEUTRAL, SUBLANG_DEFAULT),
        buffer,
        static_cast<DWORD>(sizeof(buffer) / sizeof(buffer[0])),
        nullptr);
    std::string message = "HRESULT 0x";
    char hr_text[16] = {};
    std::snprintf(hr_text, sizeof(hr_text), "%08X", static_cast<unsigned int>(hr));
    message += hr_text;
    if (written > 0) {
        std::wstring system_message(buffer, written);
        while (!system_message.empty() &&
               (system_message.back() == L'\r' || system_message.back() == L'\n')) {
            system_message.pop_back();
        }
        message += ": ";
        message += wide_to_utf8(system_message);
    }
    return message;
}

std::wstring utf8_to_wide(const char* text) {
    if (text == nullptr || text[0] == '\0') {
        return std::wstring();
    }
    const int required = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text, -1, nullptr, 0);
    if (required <= 0) {
        throw std::runtime_error("UTF-8 path conversion failed");
    }
    std::wstring wide(static_cast<size_t>(required), L'\0');
    const int written = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text, -1, wide.data(), required);
    if (written <= 0) {
        throw std::runtime_error("UTF-8 path conversion failed");
    }
    if (!wide.empty() && wide.back() == L'\0') {
        wide.pop_back();
    }
    return wide;
}

std::string windows_error_message(DWORD error) {
    wchar_t buffer[256] = {};
    const auto written = FormatMessageW(
        FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
        nullptr,
        error,
        MAKELANGID(LANG_NEUTRAL, SUBLANG_DEFAULT),
        buffer,
        static_cast<DWORD>(sizeof(buffer) / sizeof(buffer[0])),
        nullptr);
    if (written == 0) {
        return "Win32 error " + std::to_string(error);
    }
    std::wstring message(buffer, written);
    while (!message.empty() && (message.back() == L'\r' || message.back() == L'\n')) {
        message.pop_back();
    }
    return wide_to_utf8(message);
}

std::string wide_to_utf8(const std::wstring& text) {
    if (text.empty()) {
        return {};
    }
    const int required = WideCharToMultiByte(
        CP_UTF8,
        0,
        text.c_str(),
        static_cast<int>(text.size()),
        nullptr,
        0,
        nullptr,
        nullptr);
    if (required <= 0) {
        return "<unprintable path>";
    }
    std::string output(static_cast<size_t>(required), '\0');
    WideCharToMultiByte(
        CP_UTF8,
        0,
        text.c_str(),
        static_cast<int>(text.size()),
        output.data(),
        required,
        nullptr,
        nullptr);
    return output;
}

std::wstring dbgeng_dll_path_from_dir(const char* dbgeng_dir_utf8) {
    std::wstring dir = utf8_to_wide(dbgeng_dir_utf8);
    if (dir.empty()) {
        return L"dbgeng.dll";
    }
    const wchar_t last = dir.back();
    if (last != L'\\' && last != L'/') {
        dir.push_back(L'\\');
    }
    dir += L"dbgeng.dll";
    return dir;
}

int32_t ensure_dbgeng_runtime_loaded(const char* dbgeng_dir_utf8) {
    std::lock_guard<std::mutex> guard(g_runtime_mutex);
    const std::wstring dll_path = dbgeng_dll_path_from_dir(dbgeng_dir_utf8);
    // DbgEng is process-global once DebugCreate comes from one dbgeng.dll.
    // Version fallback must happen in separate worker processes owned by
    // the Rust service instead of switching DLL paths in this process.
    if (g_debug_create != nullptr) {
        if (dbgeng_dir_utf8 == nullptr || dbgeng_dir_utf8[0] == '\0') {
            return DA_DBGENG_OK;
        }
        if (!g_dbgeng_loaded_path.empty() && !dll_path.empty() && _wcsicmp(g_dbgeng_loaded_path.c_str(), dll_path.c_str()) != 0) {
            return fail(
                DA_DBGENG_ERR_INTERNAL,
                "DbgEng runtime is already loaded from " + wide_to_utf8(g_dbgeng_loaded_path) +
                    "; requested " + wide_to_utf8(dll_path));
        }
        return DA_DBGENG_OK;
    }

    HMODULE module = nullptr;
    if (dll_path == L"dbgeng.dll") {
        module = LoadLibraryW(dll_path.c_str());
    } else {
        module = LoadLibraryExW(dll_path.c_str(), nullptr, LOAD_WITH_ALTERED_SEARCH_PATH);
    }
    if (module == nullptr) {
        return fail(
            DA_DBGENG_ERR_INTERNAL,
            "LoadLibrary dbgeng.dll failed at " + wide_to_utf8(dll_path) + ": " +
                windows_error_message(GetLastError()));
    }

    auto debug_create = reinterpret_cast<DebugCreateFn>(GetProcAddress(module, "DebugCreate"));
    if (debug_create == nullptr) {
        return fail(
            DA_DBGENG_ERR_INTERNAL,
            "GetProcAddress(DebugCreate) failed: " + windows_error_message(GetLastError()));
    }

    g_dbgeng_module = module;
    g_debug_create = debug_create;
    g_dbgeng_loaded_path = dll_path;
    return DA_DBGENG_OK;
}

#endif

int32_t fail(DA_DbgEngStatus status, std::string message) noexcept {
    g_last_error = std::move(message);
    return static_cast<int32_t>(status);
}

#ifdef _WIN32
int32_t fail_hr(const char* operation, HRESULT hr) noexcept {
    std::string message = operation;
    message += " failed: ";
    message += hresult_message(hr);
    return fail(DA_DBGENG_ERR_INTERNAL, std::move(message));
}
#endif

int32_t fail_unknown() noexcept {
    return fail(DA_DBGENG_ERR_INTERNAL, "unknown native exception");
}

template <typename Fn>
int32_t guard(Fn&& fn) noexcept {
    try {
        return fn();
    } catch (const std::bad_alloc&) {
        return fail(DA_DBGENG_ERR_INTERNAL, "native allocation failed");
    } catch (const std::exception& error) {
        return fail(DA_DBGENG_ERR_INTERNAL, error.what());
    } catch (...) {
        return fail_unknown();
    }
}

void clear_text_view(DA_DbgEngTextView* out) noexcept {
    out->struct_size = sizeof(DA_DbgEngTextView);
    out->flags = 0;
    out->data = nullptr;
    out->len = 0;
    out->owner = nullptr;
}

void clear_artifact_result(DA_DbgEngArtifactResult* out) noexcept {
    out->struct_size = sizeof(DA_DbgEngArtifactResult);
    out->flags = 0;
    clear_text_view(&out->preview);
    out->full_byte_len = 0;
    out->inline_byte_limit = 0;
    out->truncated = 0;
}

int32_t set_output(DA_DbgEngTextView* out, const char* data, size_t len) {
    auto owner = std::make_unique<BufferOwner>();
    owner->bytes.assign(data, data + len);
    out->data = owner->bytes.empty() ? nullptr : owner->bytes.data();
    out->len = owner->bytes.size();
    out->owner = owner.release();
    return DA_DBGENG_OK;
}

int32_t set_output(DA_DbgEngTextView* out, const std::string& text) {
    return set_output(out, text.data(), text.size());
}

#ifdef _WIN32

// Suppress interactive symsrv/WinINet UI prompts (certificate warnings, proxy auth, EULA)
// so headless Windows services and remote node workers cannot deadlock in Session 0.
#ifndef SYMOPT_NO_PROMPTS
constexpr ULONG kSymOptNoPrompts = 0x00080000UL;
#else
constexpr ULONG kSymOptNoPrompts = SYMOPT_NO_PROMPTS;
#endif

int32_t query_session_interfaces(DbgEngSession& session) {
    HRESULT hr = session.client->QueryInterface(__uuidof(IDebugControl), reinterpret_cast<void**>(session.control.put()));
    if (FAILED(hr)) {
        return fail_hr("IDebugClient::QueryInterface(IDebugControl)", hr);
    }
    hr = session.client->QueryInterface(__uuidof(IDebugSymbols), reinterpret_cast<void**>(session.symbols.put()));
    if (FAILED(hr)) {
        return fail_hr("IDebugClient::QueryInterface(IDebugSymbols)", hr);
    }
    hr = session.symbols->AddSymbolOptions(kSymOptNoPrompts);
    if (FAILED(hr)) {
        return fail_hr("IDebugSymbols::AddSymbolOptions(SYMOPT_NO_PROMPTS)", hr);
    }
    hr = session.client->QueryInterface(__uuidof(IDebugDataSpaces), reinterpret_cast<void**>(session.data_spaces.put()));
    if (FAILED(hr)) {
        return fail_hr("IDebugClient::QueryInterface(IDebugDataSpaces)", hr);
    }
    return DA_DBGENG_OK;
}

int32_t create_session(std::unique_ptr<DbgEngSession>& session) {
    int32_t status = ensure_dbgeng_runtime_loaded(nullptr);
    if (status != DA_DBGENG_OK) {
        return status;
    }
    session = std::make_unique<DbgEngSession>();
    HRESULT hr = g_debug_create(__uuidof(IDebugClient), reinterpret_cast<void**>(session->client.put()));
    if (FAILED(hr)) {
        return fail_hr("DebugCreate", hr);
    }
    return query_session_interfaces(*session);
}

int32_t wait_for_initial_event(DbgEngSession& session, const char* operation, ULONG timeout_ms = 30'000) {
    const HRESULT hr = session.control->WaitForEvent(0, timeout_ms);
    if (hr == S_FALSE) {
        return fail(DA_DBGENG_ERR_INTERNAL, std::string(operation) + " timed out after " +
            std::to_string(timeout_ms) + " ms (S_FALSE, HRESULT 0x00000001)");
    }
    if (hr != S_OK) {
        return fail_hr(operation, hr);
    }
    return DA_DBGENG_OK;
}

int32_t wait_for_process_initial_event(DbgEngSession& session) {
    BreakingEventCallbacks callbacks;
    IDebugEventCallbacks* previous = nullptr;
    HRESULT hr = session.client->GetEventCallbacks(&previous);
    if (FAILED(hr)) {
        return fail_hr("IDebugClient::GetEventCallbacks(initial process event)", hr);
    }

    hr = session.client->SetEventCallbacks(&callbacks);
    if (FAILED(hr)) {
        if (previous != nullptr) {
            previous->Release();
        }
        return fail_hr("IDebugClient::SetEventCallbacks(initial process event)", hr);
    }

    hr = session.control->WaitForEvent(0, 30'000);

    const HRESULT restore_hr = session.client->SetEventCallbacks(previous);
    if (previous != nullptr) {
        previous->Release();
    }
    if (FAILED(restore_hr)) {
        return fail_hr("IDebugClient::SetEventCallbacks(restore)", restore_hr);
    }

    if (hr == S_OK) {
        return DA_DBGENG_OK;
    }

    ULONG execution_status = 0;
    const HRESULT status_hr = session.control->GetExecutionStatus(&execution_status);
    if (hr == E_UNEXPECTED && SUCCEEDED(status_hr) && execution_status == DEBUG_STATUS_NO_DEBUGGEE) {
        return DA_DBGENG_OK;
    }

    return fail_hr("IDebugControl::WaitForEvent(initial process event)", hr);
}

int32_t open_debug_file(DbgEngSession& session, const char* path_utf8, uint64_t input_file) {
    const std::wstring path_wide = utf8_to_wide(path_utf8);
    ComPtr<IDebugClient4> client4;
    HRESULT hr = session.client->QueryInterface(__uuidof(IDebugClient4), reinterpret_cast<void**>(client4.put()));
    if (SUCCEEDED(hr) && client4) {
        hr = client4->OpenDumpFileWide(path_wide.c_str(), input_file);
        if (FAILED(hr)) {
            return fail_hr("IDebugClient4::OpenDumpFileWide(open file)", hr);
        }
        return DA_DBGENG_OK;
    }

    if (input_file) {
        return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "DbgEng runtime cannot open input by handle");
    }
    hr = session.client->OpenDumpFile(path_utf8);
    if (FAILED(hr)) {
        return fail_hr("IDebugClient::OpenDumpFile(open file)", hr);
    }
    return DA_DBGENG_OK;
}

int32_t launch_debug_process(DbgEngSession& session, const char* command_line_utf8) {
    std::wstring command_line_wide = utf8_to_wide(command_line_utf8);
    ComPtr<IDebugClient4> client4;
    HRESULT hr = session.client->QueryInterface(__uuidof(IDebugClient4), reinterpret_cast<void**>(client4.put()));
    if (SUCCEEDED(hr) && client4) {
        hr = client4->CreateProcessWide(0, command_line_wide.data(), DEBUG_ONLY_THIS_PROCESS);
        if (FAILED(hr)) {
            return fail_hr("IDebugClient4::CreateProcessWide(launch process)", hr);
        }
        return DA_DBGENG_OK;
    }

    std::string command_line_ansi(command_line_utf8);
    hr = session.client->CreateProcess(0, command_line_ansi.data(), DEBUG_ONLY_THIS_PROCESS);
    if (FAILED(hr)) {
        return fail_hr("IDebugClient::CreateProcess(launch process)", hr);
    }
    return DA_DBGENG_OK;
}

DbgEngSession* session_from_handle(DA_DbgEngSessionHandle* handle) {
    return reinterpret_cast<DbgEngSession*>(handle);
}

HRESULT execute_native(DbgEngSession& session, const char* command) {
    bool canceled_before_entry = false;
    if (session.interaction) {
        std::lock_guard lock(session.interaction->control_mutex);
        canceled_before_entry = session.interaction->activity == 1 && session.interaction->submitted;
    }
    const HRESULT hr = canceled_before_entry ? static_cast<HRESULT>(0xd000013a) :
        session.control->Execute(DEBUG_OUTCTL_THIS_CLIENT, command, DEBUG_EXECUTE_DEFAULT);
    if (session.interaction) {
        std::lock_guard lock(session.interaction->control_mutex);
        session.interaction->native_hresult = hr;
    }
    return hr;
}

int32_t execute_command(DbgEngSession& session, const char* command_utf8, DA_DbgEngTextView* out) {
    // Temporarily replace the output callback to capture this command only.
    // Always restore the previous callback before returning so later commands
    // or other DbgEng clients do not write into the wrong buffer.
    CapturingOutputCallbacks callbacks;
    IDebugOutputCallbacks* previous = nullptr;
    HRESULT hr = session.client->GetOutputCallbacks(&previous);
    if (FAILED(hr)) {
        return fail_hr("IDebugClient::GetOutputCallbacks", hr);
    }

    hr = session.client->SetOutputCallbacks(&callbacks);
    if (FAILED(hr)) {
        if (previous != nullptr) {
            previous->Release();
        }
        return fail_hr("IDebugClient::SetOutputCallbacks", hr);
    }

    hr = execute_native(session, command_utf8);

    const HRESULT restore_hr = session.client->SetOutputCallbacks(previous);
    if (previous != nullptr) {
        previous->Release();
    }
    if (FAILED(restore_hr)) {
        return fail_hr("IDebugClient::SetOutputCallbacks(restore)", restore_hr);
    }
    if (FAILED(hr)) {
        // Do not include command_utf8 here: native errors can flow into
        // persistent service diagnostics, while commands may contain secrets.
        return fail_hr("IDebugControl::Execute", hr);
    }

    return set_output(out, callbacks.output());
}

int32_t execute_command_to_file(
    DbgEngSession& session,
    const char* command_utf8,
    const char* output_path_utf8,
    uint64_t inline_byte_limit,
    DA_DbgEngArtifactResult* out,
    const char* initial_output = nullptr) {
    const std::wstring output_path = utf8_to_wide(output_path_utf8);
    HANDLE file = CreateFileW(
        output_path.c_str(), GENERIC_WRITE, FILE_SHARE_READ, nullptr, CREATE_NEW,
        FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file == INVALID_HANDLE_VALUE) {
        return fail(DA_DBGENG_ERR_INTERNAL, "CreateFile(output artifact) failed: " + windows_error_message(GetLastError()));
    }
    const size_t preview_limit = inline_byte_limit > static_cast<uint64_t>(SIZE_MAX)
        ? SIZE_MAX
        : static_cast<size_t>(inline_byte_limit);
    FileOutputCallbacks callbacks(file, preview_limit);
    IDebugOutputCallbacks* previous = nullptr;
    HRESULT get_hr = S_OK;
    HRESULT set_hr = S_OK;
    HRESULT execute_hr = S_OK;
    HRESULT restore_hr = S_OK;
    bool callback_installed = false;
    if (initial_output != nullptr && initial_output[0] != '\0') {
        callbacks.Output(DEBUG_OUTPUT_NORMAL, initial_output);
    }
    if (callbacks.error() == ERROR_SUCCESS && command_utf8 != nullptr) {
        get_hr = session.client->GetOutputCallbacks(&previous);
        if (SUCCEEDED(get_hr)) {
            set_hr = session.client->SetOutputCallbacks(&callbacks);
            callback_installed = SUCCEEDED(set_hr);
        }
        if (callback_installed) {
            execute_hr = execute_native(session, command_utf8);
            restore_hr = session.client->SetOutputCallbacks(previous);
        }
    }
    if (previous != nullptr) previous->Release();
    const BOOL flush_ok = FlushFileBuffers(file);
    const BOOL close_ok = CloseHandle(file);
    const DA_DbgEngStatus output_error = (callback_installed || command_utf8 == nullptr)
        ? (SUCCEEDED(execute_hr) ? DA_DBGENG_ERR_OUTPUT_AFTER_SUCCESS : DA_DBGENG_ERR_OUTPUT_AFTER_FAILURE)
        : DA_DBGENG_ERR_INTERNAL;
    if (callbacks.error() != ERROR_SUCCESS) {
        return fail(output_error, "WriteFile(output artifact) failed: " + windows_error_message(callbacks.error()));
    }
    if (FAILED(get_hr)) return fail_hr("IDebugClient::GetOutputCallbacks", get_hr);
    if (FAILED(set_hr)) return fail_hr("IDebugClient::SetOutputCallbacks", set_hr);
    if (FAILED(execute_hr)) return fail_hr("IDebugControl::Execute", execute_hr);
    if (FAILED(restore_hr)) return fail(output_error, "failed to restore output callback after execution");
    if (!flush_ok || !close_ok) {
        return fail(output_error, "failed to flush or close output artifact");
    }
    const std::string preview = utf8_safe_preview(callbacks.preview());
    out->full_byte_len = callbacks.full_byte_len();
    out->inline_byte_limit = inline_byte_limit;
    out->truncated = callbacks.full_byte_len() > preview.size() ? 1 : 0;
    return set_output(&out->preview, preview);
}

#endif

} // namespace

DA_DBGENG_EXPORT int32_t da_dbgeng_abi_version(DA_DbgEngVersion* out) {
    return guard([&]() -> int32_t {
        if (out == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "out version pointer is null");
        }

        out->struct_size = sizeof(DA_DbgEngVersion);
        out->flags = 0;
        out->abi_major = 0;
        out->abi_minor = 11;
        out->abi_patch = 0;
        g_last_error.clear();
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_load_runtime(const char* dbgeng_dir_utf8) {
    return guard([&]() -> int32_t {
#ifndef _WIN32
        (void)dbgeng_dir_utf8;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        int32_t status = ensure_dbgeng_runtime_loaded(dbgeng_dir_utf8);
        if (status == DA_DBGENG_OK) {
            g_last_error.clear();
        }
        return status;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_local_kernel_info(const char* dbgeng_dir_utf8, DA_DbgEngTextView* out) {
    return guard([&]() -> int32_t {
        if (out == nullptr) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "out text view is null");
        clear_text_view(out);
#ifndef _WIN32
        (void)dbgeng_dir_utf8;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        if (!dbgeng_dir_utf8 || !std::filesystem::path(utf8_to_wide(dbgeng_dir_utf8)).is_absolute()) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "an absolute DbgEng runtime directory is required");
        }
        int32_t status = ensure_dbgeng_runtime_loaded(dbgeng_dir_utf8);
        if (status != DA_DBGENG_OK) return status;
        std::unique_ptr<DbgEngSession> session;
        status = create_session(session);
        if (status != DA_DBGENG_OK) return status;
        HRESULT hr = session->client->AttachKernel(DEBUG_ATTACH_LOCAL_KERNEL, nullptr);
        if (hr != S_OK) return fail_hr("IDebugClient::AttachKernel(local)", hr);
        status = wait_for_initial_event(*session, "IDebugControl::WaitForEvent(local kernel)");
        if (status != DA_DBGENG_OK) return status;
        ULONG debug_class = 0, qualifier = 0;
        hr = session->control->GetDebuggeeType(&debug_class, &qualifier);
        if (hr != S_OK) return fail_hr("IDebugControl::GetDebuggeeType", hr);
        if (debug_class != DEBUG_CLASS_KERNEL || qualifier != DEBUG_KERNEL_LOCAL) {
            return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng did not identify a live local kernel");
        }
        status = execute_command(*session, "vertarget", out);
        if (status == DA_DBGENG_OK) g_last_error.clear();
        return status;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_open_kdnet(
    uint16_t port, const char* key, uint32_t attach_timeout_ms, DA_DbgEngSessionHandle** out_handle) {
    return guard([&]() -> int32_t {
        if (!out_handle) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle pointer is null");
        *out_handle = nullptr;
        if (!port || !key || !*key || !attach_timeout_ms) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "KDNET port, key and attach timeout are required");
        }
#ifndef _WIN32
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        std::unique_ptr<DbgEngSession> session;
        int32_t status = create_session(session);
        if (status != DA_DBGENG_OK) return status;
        HRESULT hr = session->control->AddEngineOptions(DEBUG_ENGOPT_INITIAL_BREAK);
        if (FAILED(hr)) return fail_hr("IDebugControl::AddEngineOptions(initial break)", hr);
        std::string connection = "net:port=" + std::to_string(port) + ",key=" + key;
        hr = session->client->AttachKernel(DEBUG_ATTACH_KERNEL_CONNECTION, connection.c_str());
        SecureZeroMemory(connection.data(), connection.size());
        if (hr != S_OK) return fail_hr("IDebugClient::AttachKernel(KDNET)", hr);
        session->kdnet = true;
        // DbgEng requires an infinite kernel event wait. The deadline requests
        // an exit from the wait on another thread without breaking the target.
        std::mutex mutex;
        std::condition_variable wakeup;
        bool finished = false;
        bool exit_requested = false;
        auto watchdog = std::jthread([&] {
            std::unique_lock lock(mutex);
            if (wakeup.wait_for(lock, std::chrono::milliseconds(attach_timeout_ms), [&] { return finished; })) return;
            while (!finished) {
                lock.unlock();
                const HRESULT interrupt = session->control->SetInterrupt(DEBUG_INTERRUPT_EXIT);
                if (interrupt != E_PENDING) {
                    exit_requested = SUCCEEDED(interrupt);
                    return;
                }
                lock.lock();
                wakeup.wait_for(lock, std::chrono::milliseconds(5), [&] { return finished; });
            }
        });
        hr = session->control->WaitForEvent(0, INFINITE);
        {
            std::lock_guard lock(mutex);
            finished = true;
        }
        wakeup.notify_one();
        watchdog.join();
        if (hr == E_PENDING) {
            return fail(DA_DBGENG_ERR_INTERNAL, "KDNET attach timed out waiting for the target's first event");
        }
        if (hr != S_OK) return fail_hr("IDebugControl::WaitForEvent(KDNET attach)", hr);
        if (exit_requested) session->control->GetInterrupt();
        ULONG debug_class = 0, qualifier = 0;
        hr = session->control->GetDebuggeeType(&debug_class, &qualifier);
        if (FAILED(hr)) return fail_hr("IDebugControl::GetDebuggeeType", hr);
        if (debug_class != DEBUG_CLASS_KERNEL || qualifier != DEBUG_KERNEL_CONNECTION) {
            return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng did not identify a live kernel connection");
        }
        *out_handle = reinterpret_cast<DA_DbgEngSessionHandle*>(session.release());
        g_last_error.clear();
        return DA_DBGENG_OK;
#endif
    });
}

DA_DBGENG_EXPORT void da_dbgeng_release_view(void* owner) {
    try {
        delete static_cast<ViewOwner*>(owner);
    } catch (...) {
    }
}

DA_DBGENG_EXPORT int32_t da_dbgeng_last_error(
    char* buffer,
    size_t buffer_len,
    size_t* required_len) {
    return guard([&]() -> int32_t {
        const size_t required = g_last_error.size() + 1;
        if (required_len != nullptr) {
            *required_len = required;
        }

        if (buffer == nullptr || buffer_len < required) {
            return static_cast<int32_t>(DA_DBGENG_ERR_BUFFER_TOO_SMALL);
        }

        std::memcpy(buffer, g_last_error.c_str(), required);
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_open_file(
    const char* path_utf8,
    DA_DbgEngSessionHandle** out_handle) {
    return da_dbgeng_session_open_input_handle(path_utf8, 0, out_handle);
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_open_input_handle(
    const char* path_utf8, uint64_t input_file, DA_DbgEngSessionHandle** out_handle) {
    return guard([&]() -> int32_t {
        if (out_handle == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "out session handle pointer is null");
        }
        *out_handle = nullptr;

        if (path_utf8 == nullptr || path_utf8[0] == '\0') {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "debug file path is empty");
        }

#ifndef _WIN32
        (void)path_utf8;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        std::unique_ptr<DbgEngSession> session;
        int32_t status = create_session(session);
        if (status != DA_DBGENG_OK) {
            return status;
        }
        if (input_file && !session->input_file.open(reinterpret_cast<HANDLE>(input_file))) {
            return fail_hr("retain debugger input handle", HRESULT_FROM_WIN32(GetLastError()));
        }
        status = open_debug_file(*session, path_utf8, reinterpret_cast<ULONG64>(session->input_file.engine));
        if (status != DA_DBGENG_OK) {
            return status;
        }
        status = wait_for_initial_event(*session, "IDebugControl::WaitForEvent(open file)");
        if (status != DA_DBGENG_OK) {
            return status;
        }
        *out_handle = reinterpret_cast<DA_DbgEngSessionHandle*>(session.release());
        g_last_error.clear();
        return DA_DBGENG_OK;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_matches_input_file(
    DA_DbgEngSessionHandle* handle, uint64_t input_file, uint32_t* matches) {
    return guard([&]() -> int32_t {
        if (!handle || !input_file || !matches) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid input file identity arguments");
        }
        *matches = 0;
#ifdef _WIN32
        auto& session = *session_from_handle(handle);
        ComPtr<IDebugClient5> client;
        ULONG count = 0, type = 0;
        ULONG64 engine_file = 0;
        if (FAILED(session.client->QueryInterface(__uuidof(IDebugClient5), reinterpret_cast<void**>(client.put()))) ||
            FAILED(client->GetNumberDumpFiles(&count)) || count != 1 ||
            FAILED(client->GetDumpFileWide(0, nullptr, 0, nullptr, &engine_file, &type))) {
            return DA_DBGENG_OK;
        }
        FILE_ID_INFO input{}, opened{};
        if (::GetFileInformationByHandleEx(reinterpret_cast<HANDLE>(input_file), FileIdInfo, &input, sizeof(input)) &&
            ::GetFileInformationByHandleEx(reinterpret_cast<HANDLE>(engine_file), FileIdInfo, &opened, sizeof(opened))) {
            *matches = input.VolumeSerialNumber == opened.VolumeSerialNumber &&
                std::memcmp(input.FileId.Identifier, opened.FileId.Identifier, sizeof(input.FileId.Identifier)) == 0;
        }
#endif
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_process_instance(
    DA_DbgEngSessionHandle* handle, uint32_t* pid, uint64_t* creation_time) {
    return guard([&]() -> int32_t {
        if (!handle || !pid || !creation_time) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid process identity arguments");
        }
        *pid = 0;
        *creation_time = 0;
#ifdef _WIN32
        auto& session = *session_from_handle(handle);
        ComPtr<IDebugSystemObjects> systems;
        ULONG debug_class = 0, qualifier = 0;
        ULONG64 process_value = 0;
        if (FAILED(session.control->GetDebuggeeType(&debug_class, &qualifier)) ||
            debug_class != DEBUG_CLASS_USER_WINDOWS ||
            (qualifier != DEBUG_USER_WINDOWS_PROCESS && qualifier != DEBUG_USER_WINDOWS_PROCESS_SERVER) ||
            FAILED(session.client->QueryInterface(__uuidof(IDebugSystemObjects), reinterpret_cast<void**>(systems.put()))) ||
            FAILED(systems->GetCurrentProcessHandle(&process_value)) || process_value == 0) {
            return DA_DBGENG_OK;
        }
        const auto process = reinterpret_cast<HANDLE>(process_value);
        ULONG expected_pid = 0;
        FILETIME created{}, exited{}, kernel{}, user{};
        if (SUCCEEDED(systems->GetCurrentProcessSystemId(&expected_pid)) && expected_pid != 0 &&
            ::GetProcessId(process) == expected_pid && ::GetProcessTimes(process, &created, &exited, &kernel, &user)) {
            *pid = expected_pid;
            *creation_time = (uint64_t(created.dwHighDateTime) << 32) | created.dwLowDateTime;
        }
#endif
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_attach_process(
    uint32_t pid, DA_DbgEngSessionHandle** out_handle) {
    return da_dbgeng_session_attach_process_mode(pid, 0, out_handle);
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_attach_process_mode(
    uint32_t pid,
    uint32_t invasive,
    DA_DbgEngSessionHandle** out_handle) {
    return guard([&]() -> int32_t {
        if (out_handle == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "out session handle pointer is null");
        }
        *out_handle = nullptr;

        if (pid == 0 || invasive > 1) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "attach pid must be greater than zero");
        }

#ifndef _WIN32
        (void)pid;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        std::unique_ptr<DbgEngSession> session;
        int32_t status = create_session(session);
        if (status != DA_DBGENG_OK) {
            return status;
        }
        // Taking debug control requires an explicit invasive choice.
        HRESULT hr = session->client->AttachProcess(
            0,
            pid,
            invasive ? DEBUG_ATTACH_DEFAULT : (DEBUG_ATTACH_NONINVASIVE | DEBUG_ATTACH_NONINVASIVE_NO_SUSPEND));
        if (FAILED(hr)) {
            return fail_hr("IDebugClient::AttachProcess", hr);
        }
        session->detach_processes_on_close = true;
        if (invasive) {
            status = wait_for_process_initial_event(*session);
            if (status != DA_DBGENG_OK) { return status; }
            // Process options require an established live target. Set this before
            // publishing the session, so forced debugger exit preserves externals.
            const HRESULT options_hr = session->client->AddProcessOptions(DEBUG_PROCESS_DETACH_ON_EXIT);
            if (FAILED(options_hr)) { return fail_hr("AddProcessOptions(detach on exit)", options_hr); }
        } else {
            status = wait_for_initial_event(*session, "IDebugControl::WaitForEvent(noninvasive attach)", 1'000);
            if (status != DA_DBGENG_OK) { return status; }
        }
        *out_handle = reinterpret_cast<DA_DbgEngSessionHandle*>(session.release());
        g_last_error.clear();
        return DA_DBGENG_OK;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_launch_process(
    const char* command_line_utf8,
    DA_DbgEngSessionHandle** out_handle) {
    return guard([&]() -> int32_t {
        if (out_handle == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "out session handle pointer is null");
        }
        *out_handle = nullptr;

        if (command_line_utf8 == nullptr || command_line_utf8[0] == '\0') {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "launch command line is empty");
        }

#ifndef _WIN32
        (void)command_line_utf8;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        std::unique_ptr<DbgEngSession> session;
        int32_t status = create_session(session);
        if (status != DA_DBGENG_OK) {
            return status;
        }
        status = launch_debug_process(*session, command_line_utf8);
        if (status != DA_DBGENG_OK) {
            return status;
        }
        session->detach_processes_on_close = true;
        session->unpublished_launch = true;
        status = wait_for_process_initial_event(*session);
        if (status != DA_DBGENG_OK) {
            return status;
        }
        *out_handle = reinterpret_cast<DA_DbgEngSessionHandle*>(session.release());
        g_last_error.clear();
        return DA_DBGENG_OK;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_execute(
    DA_DbgEngSessionHandle* handle,
    const char* command_utf8,
    DA_DbgEngTextView* out) {
    return guard([&]() -> int32_t {
        if (out == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "out text view pointer is null");
        }
        clear_text_view(out);

        if (handle == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle is null");
        }
        if (command_utf8 == nullptr || command_utf8[0] == '\0') {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "debug command is empty");
        }

#ifndef _WIN32
        (void)handle;
        (void)command_utf8;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        int32_t status = execute_command(*session_from_handle(handle), command_utf8, out);
        if (status == DA_DBGENG_OK) {
            g_last_error.clear();
        }
        return status;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_execute_to_file(
    DA_DbgEngSessionHandle* handle,
    const char* command_utf8,
    const char* output_path_utf8,
    uint64_t inline_byte_limit,
    DA_DbgEngArtifactResult* out) {
    return guard([&]() -> int32_t {
        if (out == nullptr || out->struct_size < sizeof(DA_DbgEngArtifactResult)) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "artifact result buffer is invalid");
        }
        clear_artifact_result(out);
        if (handle == nullptr) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle is null");
        if (command_utf8 == nullptr || command_utf8[0] == '\0') return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "debug command is empty");
        if (output_path_utf8 == nullptr || output_path_utf8[0] == '\0') return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "output path is empty");
#ifndef _WIN32
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        int32_t status = execute_command_to_file(
            *session_from_handle(handle), command_utf8, output_path_utf8, inline_byte_limit, out);
        if (status == DA_DBGENG_OK) g_last_error.clear();
        return status;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_add_symbols(
    DA_DbgEngSessionHandle* handle,
    const char* symbol_path_utf8,
    int32_t reload,
    DA_DbgEngTextView* out) {
    return guard([&]() -> int32_t {
        if (out == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "out text view pointer is null");
        }
        clear_text_view(out);

        if (handle == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle is null");
        }
        if (symbol_path_utf8 == nullptr || symbol_path_utf8[0] == '\0') {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "symbol path is empty");
        }

#ifndef _WIN32
        (void)handle;
        (void)symbol_path_utf8;
        (void)reload;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        auto& session = *session_from_handle(handle);
        HRESULT hr = session.symbols->AppendSymbolPath(symbol_path_utf8);
        if (FAILED(hr)) {
            return fail_hr("IDebugSymbols::AppendSymbolPath", hr);
        }

        std::string output = "symbol path appended\n";
        if (reload != 0) {
            DA_DbgEngTextView reload_output{};
            clear_text_view(&reload_output);
            int32_t status = execute_command(session, ".reload", &reload_output);
            if (status != DA_DBGENG_OK) {
                da_dbgeng_release_view(reload_output.owner);
                return status;
            }
            if (reload_output.data != nullptr && reload_output.len > 0) {
                output.append(reload_output.data, reload_output.len);
            }
            da_dbgeng_release_view(reload_output.owner);
        }

        g_last_error.clear();
        return set_output(out, output);
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_add_symbols_to_file(
    DA_DbgEngSessionHandle* handle,
    const char* symbol_path_utf8,
    int32_t reload,
    const char* output_path_utf8,
    uint64_t inline_byte_limit,
    DA_DbgEngArtifactResult* out) {
    return guard([&]() -> int32_t {
        if (out == nullptr || out->struct_size < sizeof(DA_DbgEngArtifactResult)) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "artifact result buffer is invalid");
        }
        clear_text_view(&out->preview);
        out->full_byte_len = 0;
        out->inline_byte_limit = inline_byte_limit;
        out->truncated = 0;
        if (handle == nullptr) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle is null");
        if (symbol_path_utf8 == nullptr || symbol_path_utf8[0] == '\0') {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "symbol path is empty");
        }
        if (output_path_utf8 == nullptr || output_path_utf8[0] == '\0') {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "output path is empty");
        }
#ifndef _WIN32
        (void)reload;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        auto& session = *session_from_handle(handle);
        const HRESULT hr = session.symbols->AppendSymbolPath(symbol_path_utf8);
        if (FAILED(hr)) return fail_hr("IDebugSymbols::AppendSymbolPath", hr);
        const int32_t status = execute_command_to_file(
            session,
            reload != 0 ? ".reload" : nullptr,
            output_path_utf8,
            inline_byte_limit,
            out,
            "symbol path appended\n");
        if (status == DA_DBGENG_OK) g_last_error.clear();
        return status;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_read_virtual(
    DA_DbgEngSessionHandle* handle,
    uint64_t address,
    uint32_t length,
    DA_DbgEngTextView* out) {
    return guard([&]() -> int32_t {
        if (out == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "out byte view pointer is null");
        }
        clear_text_view(out);

        if (handle == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle is null");
        }
        if (length == 0) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "read length must be greater than zero");
        }

#ifndef _WIN32
        (void)handle;
        (void)address;
        (void)length;
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#else
        auto owner = std::make_unique<BufferOwner>();
        owner->bytes.resize(length);
        ULONG bytes_read = 0;
        HRESULT hr = session_from_handle(handle)->data_spaces->ReadVirtual(
            address,
            owner->bytes.data(),
            length,
            &bytes_read);
        if (FAILED(hr)) {
            char operation[128] = {};
            std::snprintf(
                operation,
                sizeof(operation),
                "IDebugDataSpaces::ReadVirtual(address=0x%llX,length=%u)",
                static_cast<unsigned long long>(address),
                length);
            return fail_hr(operation, hr);
        }
        owner->bytes.resize(std::min<size_t>(owner->bytes.size(), bytes_read));
        out->data = owner->bytes.empty() ? nullptr : owner->bytes.data();
        out->len = owner->bytes.size();
        out->owner = owner.release();
        g_last_error.clear();
        return DA_DBGENG_OK;
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_state(DA_DbgEngSessionHandle* handle, DA_DbgEngState* out) {
    return guard([&]() -> int32_t {
        if (!handle || !out || out->struct_size < sizeof(DA_DbgEngState)) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid state arguments");
        }
        out->target_state = 0;
        out->process_id = 0;
        out->thread_id = UINT32_MAX;
        out->frame_index = UINT32_MAX;
#ifdef _WIN32
        auto& session = *session_from_handle(handle);
        ULONG status = 0;
        if (SUCCEEDED(session.control->GetExecutionStatus(&status))) {
            switch (status & DEBUG_STATUS_MASK) {
            case DEBUG_STATUS_BREAK: out->target_state = 2; break;
            case DEBUG_STATUS_NO_DEBUGGEE: out->target_state = 3; break;
            case DEBUG_STATUS_GO:
            case DEBUG_STATUS_GO_HANDLED:
            case DEBUG_STATUS_GO_NOT_HANDLED:
            case DEBUG_STATUS_STEP_OVER:
            case DEBUG_STATUS_STEP_INTO:
            case DEBUG_STATUS_STEP_BRANCH: out->target_state = 1; break;
            default: break;
            }
        }
        // A KDNET target has no corresponding process or thread on this host.
        if (session.kdnet) return DA_DBGENG_OK;
        // Resolving a user dump's scope frame can synchronously fetch PDBs.
        // This snapshot is on the reply path even for open and register reads.
        ULONG debug_class = 0, qualifier = 0;
        const bool user_dump = SUCCEEDED(session.control->GetDebuggeeType(&debug_class, &qualifier)) &&
            debug_class == DEBUG_CLASS_USER_WINDOWS &&
            (qualifier == DEBUG_USER_WINDOWS_SMALL_DUMP || qualifier == DEBUG_USER_WINDOWS_DUMP);
        ComPtr<IDebugSymbols3> scoped_symbols;
        if (!user_dump &&
            SUCCEEDED(session.client->QueryInterface(__uuidof(IDebugSymbols3), reinterpret_cast<void**>(scoped_symbols.put())))) {
            ULONG frame = 0;
            if (SUCCEEDED(scoped_symbols->GetCurrentScopeFrameIndex(&frame))) out->frame_index = frame;
        }
        ComPtr<IDebugSystemObjects> systems;
        if (SUCCEEDED(session.client->QueryInterface(__uuidof(IDebugSystemObjects), reinterpret_cast<void**>(systems.put())))) {
            ULONG pid = 0;
            if (SUCCEEDED(systems->GetCurrentProcessSystemId(&pid))) out->process_id = pid;
            ULONG tid = 0;
            if (SUCCEEDED(systems->GetCurrentThreadId(&tid))) out->thread_id = tid;
        }
#endif
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_commit_launch(DA_DbgEngSessionHandle* handle) {
    return guard([&]() -> int32_t {
        if (!handle) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle is null");
#ifdef _WIN32
        session_from_handle(handle)->unpublished_launch = false;
#endif
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_detach(DA_DbgEngSessionHandle* handle) {
    return guard([&]() -> int32_t {
        if (!handle) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle is null");
#ifdef _WIN32
        auto& session = *session_from_handle(handle);
        if (!session.client) return DA_DBGENG_OK;
        session.disable_interaction();
        if (session.detach_processes_on_close) {
            ULONG status = 0;
            const bool no_debuggee = SUCCEEDED(session.control->GetExecutionStatus(&status)) &&
                (status & DEBUG_STATUS_MASK) == DEBUG_STATUS_NO_DEBUGGEE;
            if (!no_debuggee) {
                const HRESULT hr = session.client->DetachProcesses();
                if (FAILED(hr)) return fail_hr("IDebugClient::DetachProcesses", hr);
            }
            session.detach_processes_on_close = false;
        }
        const HRESULT hr = session.client->EndSession(session.kdnet ? DEBUG_END_ACTIVE_DETACH : DEBUG_END_PASSIVE);
        if (FAILED(hr)) return fail_hr("IDebugClient::EndSession", hr);
        session.client.reset();
#endif
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_close(DA_DbgEngSessionHandle* handle) {
    return guard([&]() -> int32_t {
        if (handle == nullptr) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "session handle is null");
        }
#ifdef _WIN32
        delete reinterpret_cast<DbgEngSession*>(handle);
#else
        (void)handle;
#endif
        g_last_error.clear();
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_enable_interaction(
    DA_DbgEngSessionHandle* handle, const char* path, DA_DbgEngControlHandle** out) {
    return guard([&]() -> int32_t {
        if (!handle || !path || !*path || !out) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid interaction arguments");
        *out = nullptr;
#ifdef _WIN32
        auto& session = *session_from_handle(handle);
        if (session.interaction || !session.client) return fail(DA_DBGENG_ERR_BUSY, "interaction already configured or session closed");
        auto state = std::make_shared<InteractionState>();
        state->output = CreateFileW(utf8_to_wide(path).c_str(), GENERIC_WRITE, FILE_SHARE_READ,
            nullptr, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, nullptr);
        if (state->output == INVALID_HANDLE_VALUE) return fail_hr("CreateFile(session output)", HRESULT_FROM_WIN32(GetLastError()));
        state->control = session.control.get();
        auto events = std::make_unique<SessionEventCallbacks>(state);
        auto output = std::make_unique<SessionOutputCallbacks>(state);
        auto input = std::make_unique<SessionInputCallbacks>(state);
        auto control = std::make_unique<InteractionHandle>();
        control->state = state;
        session.interaction = state;
        session.events = std::move(events);
        session.output = std::move(output);
        session.input = std::move(input);
        HRESULT hr = session.client->SetEventCallbacks(session.events.get());
        if (SUCCEEDED(hr)) hr = session.client->SetOutputCallbacks(session.output.get());
        if (SUCCEEDED(hr)) hr = session.client->SetInputCallbacks(session.input.get());
        if (FAILED(hr)) { session.disable_interaction(); return fail_hr("install session callbacks", hr); }
        *out = reinterpret_cast<DA_DbgEngControlHandle*>(control.release());
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_control_release(DA_DbgEngControlHandle* handle) {
    return guard([&]() -> int32_t {
#ifdef _WIN32
        delete reinterpret_cast<InteractionHandle*>(handle);
#else
        (void)handle;
#endif
        return DA_DBGENG_OK;
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_control_interrupt(
    DA_DbgEngControlHandle* handle, uint64_t epoch, uint32_t kind, int32_t* native_hr) {
    return guard([&]() -> int32_t {
        if (!handle || !native_hr || kind > 2) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid interrupt arguments");
        *native_hr = 0;
#ifdef _WIN32
        auto& state = *reinterpret_cast<InteractionHandle*>(handle)->state;
        std::lock_guard lock(state.control_mutex);
        if (!state.control || !state.activity || state.epoch != epoch)
            return fail(DA_DBGENG_ERR_STALE_ACTIVITY, "activity finished, replaced or session closed");
        if ((state.activity == 1 && kind != 1) || (state.activity == 2 && kind == 1))
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "interrupt kind does not match activity");
        if (kind == 2) state.exit_requested = true;
        *native_hr = state.control->SetInterrupt(kind);
        if (SUCCEEDED(*native_hr)) state.submitted = true;
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_begin_activity(
    DA_DbgEngSessionHandle* handle, uint32_t kind, uint64_t* epoch) {
    return guard([&]() -> int32_t {
        if (!handle || !epoch || (kind != 1 && kind != 2)) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid activity arguments");
#ifdef _WIN32
        auto shared = session_from_handle(handle)->interaction;
        if (!shared) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "interaction not configured");
        auto& state = *shared;
        std::lock_guard lock(state.control_mutex);
        if (!state.control || state.activity || state.epoch == UINT64_MAX) return fail(DA_DBGENG_ERR_BUSY, "activity unavailable");
        *epoch = ++state.epoch;
        state.activity = kind;
        state.event_epoch.store(*epoch);
        state.submitted = state.exit_requested = false;
        state.native_hresult = S_OK;
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_end_activity(
    DA_DbgEngSessionHandle* handle, uint64_t epoch, int32_t* native_hr) {
    return guard([&]() -> int32_t {
        if (!handle || !native_hr) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid activity arguments");
#ifdef _WIN32
        auto shared = session_from_handle(handle)->interaction;
        if (!shared) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "interaction not configured");
        auto& state = *shared;
        std::lock_guard lock(state.control_mutex);
        if (!state.activity || state.epoch != epoch) return fail(DA_DBGENG_ERR_STALE_ACTIVITY, "stale activity");
        *native_hr = state.native_hresult;
        state.activity = 0;
        state.event_epoch.store(0);
        // Arbitrate completion and late requests before allowing another activity.
        if (state.submitted && state.control) state.control->GetInterrupt();
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_activity_observed_stop(
    DA_DbgEngSessionHandle* handle, uint64_t epoch, uint64_t* observed_at_ms) {
    return guard([&]() -> int32_t {
        if (!handle || !epoch || !observed_at_ms) {
            return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid activity observation arguments");
        }
#ifdef _WIN32
        auto shared = session_from_handle(handle)->interaction;
        if (!shared) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "interaction not configured");
        *observed_at_ms = 0;
        if (shared->stop_epoch.load() == epoch && shared->wait_timeout_epoch.load() != epoch) {
            *observed_at_ms = shared->stop_observed_at_ms.load();
        }
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_has_enabled_breakpoints(
    DA_DbgEngSessionHandle* handle, uint32_t* enabled, uint64_t* revision) {
    return guard([&]() -> int32_t {
        if (!handle || !enabled || !revision) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid breakpoint query arguments");
#ifdef _WIN32
        auto& session = *session_from_handle(handle);
        auto shared = session.interaction;
        if (!session.kdnet || !shared) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "KDNET interaction not configured");
        *revision = shared->breakpoint_revision.load();
        ULONG count = 0;
        HRESULT hr = session.control->GetNumberBreakpoints(&count);
        if (hr != S_OK) return fail_hr("IDebugControl::GetNumberBreakpoints", hr);
        *enabled = 0;
        for (ULONG index = 0; index < count; ++index) {
            DEBUG_BREAKPOINT_PARAMETERS parameters{};
            hr = session.control->GetBreakpointParameters(1, nullptr, index, &parameters);
            if (hr != S_OK) return fail_hr("IDebugControl::GetBreakpointParameters", hr);
            if (parameters.Id == DEBUG_ANY_ID) {
                return fail(DA_DBGENG_ERR_INTERNAL, "breakpoint parameters unavailable");
            }
            if (parameters.Flags & DEBUG_BREAKPOINT_ENABLED) {
                *enabled = 1;
                break;
            }
        }
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_control_kdnet_close_ready(
    DA_DbgEngControlHandle* handle, uint64_t epoch, uint64_t breakpoint_revision, uint32_t* ready) {
    return guard([&]() -> int32_t {
        if (!handle || !ready) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid KDNET close arguments");
#ifdef _WIN32
        auto& state = *reinterpret_cast<InteractionHandle*>(handle)->state;
        std::lock_guard lock(state.control_mutex);
        *ready = state.activity == 2 && state.epoch == epoch && !state.submitted &&
                 state.running_epoch.load() == epoch && state.stop_epoch.load() != epoch &&
                 state.wait_timeout_epoch.load() != epoch &&
                 state.wait_returned_epoch.load() != epoch &&
                 state.breakpoint_revision.load() == breakpoint_revision;
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_session_wait_event(
    DA_DbgEngSessionHandle* handle, uint64_t epoch, int32_t* native_hr) {
    return guard([&]() -> int32_t {
        if (!handle || !native_hr) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid wait arguments");
#ifdef _WIN32
        auto& session = *session_from_handle(handle);
        auto shared = session.interaction;
        if (!shared) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "interaction not configured");
        bool exit_requested;
        {
            std::lock_guard lock(shared->control_mutex);
            if (shared->epoch != epoch || shared->activity != 2) return fail(DA_DBGENG_ERR_STALE_ACTIVITY, "stale wait");
            exit_requested = shared->exit_requested;
        }
        // EXIT can race entry. Control caller retries E_PENDING for the same epoch.
        *native_hr = exit_requested ? E_PENDING : session.control->WaitForEvent(0, INFINITE);
        shared->wait_returned_epoch.store(epoch);
        { std::lock_guard lock(shared->control_mutex); shared->native_hresult = *native_hr; }
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}

DA_DBGENG_EXPORT int32_t da_dbgeng_control_read_events(DA_DbgEngControlHandle* handle, DA_DbgEngEvents* out) {
    return guard([&]() -> int32_t {
        if (!handle || !out || out->struct_size < sizeof(*out)) return fail(DA_DBGENG_ERR_INVALID_ARGUMENT, "invalid events arguments");
        out->data = nullptr; out->len = 0; out->owner = nullptr;
#ifdef _WIN32
        auto& state = *reinterpret_cast<InteractionHandle*>(handle)->state;
        auto owner = std::make_unique<InteractionEventsOwner>();
        std::lock_guard lock(state.events_mutex);
        owner->events.reserve(state.events.size() + 1);
        const auto gaps = state.dropped + state.allocation_gaps.exchange(0);
        if (gaps) owner->events.push_back({state.events.empty() ? state.sequence : state.events.front().sequence - 1, 0, gaps, 6, 0});
        owner->events.insert(owner->events.end(), state.events.begin(), state.events.end());
        state.events.clear(); state.dropped = 0;
        out->output_error = state.output_error;
        out->output_byte_len = state.output_bytes;
        out->data = owner->events.data(); out->len = owner->events.size(); out->owner = owner.release();
        return DA_DBGENG_OK;
#else
        return fail(DA_DBGENG_ERR_INTERNAL, "DbgEng is only available on Windows");
#endif
    });
}
