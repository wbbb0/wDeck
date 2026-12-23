#define UNICODE
#define _UNICODE
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <objbase.h>
#include <d3d11.h>
#include <mmsystem.h>
#include <vfw.h>
#include <strsafe.h>
#include <string.h>
#include <wchar.h>

#define PATH_CAP 2048
#define SAVE_MAX 1000000
#define FRAME_TIMER 1

static WCHAR home[PATH_CAP], portable[PATH_CAP], profile[PATH_CAP],
    report[PATH_CAP], movie[PATH_CAP], tone[PATH_CAP];
static unsigned before_portable, before_profile;
static BOOL portable_exists, profile_exists, glyphs_ok, audio_ok, video_ok;
static unsigned key_down, key_up, mouse_down, mouse_up, mouse_moves, shown_frames;
static HRESULT d3d_result = E_FAIL;
static D3D_FEATURE_LEVEL d3d_level;
static PAVIFILE avi;
static PAVISTREAM stream;
static PGETFRAME decoder;
static LONG frame_first, frame_count;
static HRESULT avi_open_status = E_FAIL, stream_status = E_FAIL;
static BOOL raw_stream;
static BITMAPINFOHEADER frame_format;
static BYTE raw_frame[160*90*3];
static HFONT title_font;
static BOOL auto_close;

static BOOL path_join(WCHAR *out, const WCHAR *base, const WCHAR *leaf) {
    return SUCCEEDED(StringCchPrintfW(out, PATH_CAP, L"%s\\%s", base, leaf));
}

static BOOL write_atomic(const WCHAR *path, const void *bytes, DWORD length) {
    WCHAR temp[PATH_CAP];
    DWORD written = 0;
    HANDLE file;
    BOOL ok;
    if (FAILED(StringCchPrintfW(temp, PATH_CAP, L"%s.wdeck-fixture-%lu.tmp",
                               path, GetCurrentProcessId())))
        return FALSE;
    file = CreateFileW(temp, GENERIC_WRITE, 0, NULL, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) return FALSE;
    ok = WriteFile(file, bytes, length, &written, NULL) && written == length && FlushFileBuffers(file);
    CloseHandle(file);
    if (ok) ok = MoveFileExW(temp, path, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH);
    if (!ok) DeleteFileW(temp);
    return ok;
}

static BOOL read_exact_small(const WCHAR *path, void *buffer, DWORD maximum,
                             DWORD *bytes, BOOL *missing) {
    HANDLE file = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
                              FILE_FLAG_OPEN_REPARSE_POINT, NULL);
    BY_HANDLE_FILE_INFORMATION info;
    BOOL result;
    *missing = FALSE;
    if (file == INVALID_HANDLE_VALUE) {
        *missing = GetLastError() == ERROR_FILE_NOT_FOUND || GetLastError() == ERROR_PATH_NOT_FOUND;
        return FALSE;
    }
    result = GetFileInformationByHandle(file, &info)
        && !(info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
        && !info.nFileSizeHigh && info.nFileSizeLow <= maximum
        && ReadFile(file, buffer, maximum, bytes, NULL) && *bytes == info.nFileSizeLow;
    CloseHandle(file);
    return result;
}

static BOOL confirm_fixture(void) {
    WCHAR marker[PATH_CAP];
    char actual[20] = {0};
    const char expected[] = "WDECK-FIXTURE-1\n";
    DWORD n = 0;
    BOOL missing;
    DWORD size = GetModuleFileNameW(NULL, home, PATH_CAP);
    if (!size || size >= PATH_CAP) return FALSE;
    while (size && home[size - 1] != L'\\') --size;
    if (!size) return FALSE;
    home[size - 1] = L'\0';
    if (!path_join(marker, home, L"wdeck-fixture.marker")
        || !read_exact_small(marker, actual, sizeof actual, &n, &missing)) return FALSE;
    return n == sizeof expected - 1 && memcmp(actual, expected, n) == 0;
}

static BOOL mkdir_plain(const WCHAR *path) {
    DWORD attrs;
    if (!CreateDirectoryW(path, NULL) && GetLastError() != ERROR_ALREADY_EXISTS) return FALSE;
    attrs = GetFileAttributesW(path);
    return attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY)
           && !(attrs & FILE_ATTRIBUTE_REPARSE_POINT);
}

static BOOL configure_paths(void) {
    WCHAR save[PATH_CAP], roaming[PATH_CAP], directory[PATH_CAP], leaf[PATH_CAP];
    DWORD length = GetEnvironmentVariableW(L"APPDATA", roaming, PATH_CAP);
    if (!length || length >= PATH_CAP - 1 || !((roaming[0] == L'C' || roaming[0] == L'c')
        && roaming[1] == L':' && roaming[2] == L'\\')) return FALSE;
    if (!path_join(leaf, roaming, sizeof(void *) == 4 ? L"wDeckFixture-32" : L"wDeckFixture-64")
        || !mkdir_plain(leaf) || !path_join(directory, leaf, L"続き") || !mkdir_plain(directory))
        return FALSE;
    return path_join(save, home, L"save") && mkdir_plain(save)
        && path_join(portable, save, L"第一章.sav") && path_join(profile, directory, L"記録.sav")
        && path_join(report, home, L"fixture-result.json") && path_join(movie, home, L"clip.avi")
        && path_join(tone, home, L"tone.wav");
}

static BOOL read_save(const WCHAR *path, unsigned *value, BOOL *existed) {
    char bytes[64] = {0};
    const char *prefix = "WDECK-FIXTURE-1\n";
    DWORD pos;
    DWORD n = 0;
    BOOL missing;
    if (!read_exact_small(path, bytes, sizeof bytes - 1, &n, &missing)) {
        if (!missing) return FALSE;
        *value = 0;
        *existed = FALSE;
        return TRUE;
    }
    pos = (DWORD)strlen(prefix);
    if (n < pos + 2 || memcmp(bytes, prefix, pos) != 0 || bytes[n - 1] != '\n') return FALSE;
    *value = 0;
    for (; pos < n - 1; ++pos) {
        if (bytes[pos] < '0' || bytes[pos] > '9') return FALSE;
        *value = *value * 10 + (unsigned)(bytes[pos] - '0');
        if (*value >= SAVE_MAX) return FALSE;
    }
    *existed = TRUE;
    return TRUE;
}

static BOOL write_save(const WCHAR *path, unsigned value, BOOL existed) {
    char text[48];
    unsigned previous = 0;
    BOOL present;
    if (!read_save(path, &previous, &present) || previous + 1 != value || present != existed)
        return FALSE;
    if (FAILED(StringCchPrintfA(text, sizeof text, "WDECK-FIXTURE-1\n%u\n", value))) return FALSE;
    return write_atomic(path, text, (DWORD)strlen(text));
}

static void report_state(const char *phase, BOOL saved_portable, BOOL saved_profile) {
    char text[1024];
    if (SUCCEEDED(StringCchPrintfA(
        text, sizeof text,
        "{\n \"phase\":\"%s\", \"arch\":%u,\n"
        " \"portable_present_before\":%u, \"profile_present_before\":%u,\n"
        " \"portable_read\":%u, \"profile_read\":%u, \"portable_written\":%u, \"profile_written\":%u,\n"
        " \"cjk_glyphs\":%u, \"d3d11_ok\":%u, \"d3d11_hresult\":\"0x%08X\", \"feature_level\":%u,\n"
        " \"avi_file\":\"0x%08X\", \"avi_stream\":\"0x%08X\", \"raw_stream\":%u,\n"
        " \"video_open\":%u, \"video_frames\":%u, \"audio_api_ok\":%u,\n"
        " \"f6_down\":%u, \"f6_up\":%u, \"left_down\":%u, \"left_up\":%u, \"mouse_moves\":%u\n}\n",
        phase, (unsigned)(sizeof(void *) * 8), portable_exists != 0, profile_exists != 0,
        before_portable, before_profile, saved_portable ? before_portable + 1 : 0,
        saved_profile ? before_profile + 1 : 0, glyphs_ok != 0, SUCCEEDED(d3d_result),
        (unsigned)d3d_result, (unsigned)d3d_level, (unsigned)avi_open_status,
        (unsigned)stream_status, raw_stream != 0, video_ok != 0, shown_frames, audio_ok != 0,
        key_down, key_up, mouse_down, mouse_up, mouse_moves))) {
        write_atomic(report, text, (DWORD)strlen(text));
    }
}

static void media_open(void) {
    LONG size = sizeof(frame_format);
    AVIFileInit();
    avi_open_status = AVIFileOpenW(&avi, movie, OF_READ | OF_SHARE_DENY_WRITE, NULL);
    if (avi_open_status != AVIERR_OK) return;
    stream_status = AVIFileGetStream(avi, &stream, streamtypeVIDEO, 0);
    if (stream_status == AVIERR_OK) {
        decoder = AVIStreamGetFrameOpen(stream, NULL);
        frame_first = AVIStreamStart(stream);
        frame_count = AVIStreamLength(stream);
        /* A raw BI_RGB stream needs no installed compression driver. */
        if (!decoder && AVIStreamReadFormat(stream, frame_first, &frame_format, &size) == AVIERR_OK
            && size == sizeof(frame_format) && frame_format.biWidth == 160 && frame_format.biHeight == 90
            && frame_format.biCompression == BI_RGB && frame_format.biBitCount == 24)
            raw_stream = TRUE;
        video_ok = (raw_stream || decoder != NULL) && frame_first >= 0 && frame_count > 0;
    }
}

static void media_close(void) {
    PlaySoundW(NULL, NULL, 0);
    if (decoder) AVIStreamGetFrameClose(decoder);
    if (stream) AVIStreamRelease(stream);
    if (avi) AVIFileRelease(avi);
    AVIFileExit();
}

static void draw(HWND window) {
    PAINTSTRUCT paint;
    HDC dc = BeginPaint(window, &paint);
    HGDIOBJ old = SelectObject(dc, title_font);
    RECT client;
    WCHAR line[200];
    const WCHAR title[] = L"日本語の表示・保存の検証";
    const WCHAR help[] = L"F6  入力の試験     F7  音声     F10  終了";
    GetClientRect(window, &client);
    FillRect(dc, &client, (HBRUSH)(COLOR_WINDOW + 1));
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, RGB(26, 31, 44));
    TextOutW(dc, 26, 20, title, (int)wcslen(title));
    TextOutW(dc, 26, 62, help, (int)wcslen(help));
    if (SUCCEEDED(StringCchPrintfW(line, 200,
            L"便携 %u    前回のCドライブ %u    D3D11 %s", before_portable,
            before_profile, SUCCEEDED(d3d_result) ? L"OK" : L" unavailable"))) {
        TextOutW(dc, 26, 103, line, (int)wcslen(line));
    }
    if (video_ok) {
        LONG bytes = 0, count = 0, index = frame_first + (LONG)(shown_frames % (unsigned)frame_count);
        BITMAPINFOHEADER *bitmap = NULL;
        if (decoder) bitmap = AVIStreamGetFrame(decoder, index);
        else if (raw_stream && AVIStreamRead(stream, index, 1, raw_frame, sizeof(raw_frame), &bytes, &count) == AVIERR_OK
                 && bytes == sizeof(raw_frame) && count == 1) bitmap = &frame_format;
        if (bitmap && bitmap->biSize == sizeof(BITMAPINFOHEADER) && bitmap->biBitCount == 24
            && bitmap->biCompression == BI_RGB && bitmap->biWidth == 160 && bitmap->biHeight == 90) {
            if (StretchDIBits(dc, 26, 156, 480, 270, 0, 0, 160, 90,
                             raw_stream ? raw_frame : (const BYTE *)bitmap + bitmap->biSize, (const BITMAPINFO *)bitmap,
                             DIB_RGB_COLORS, SRCCOPY) != GDI_ERROR) ++shown_frames;
        }
    }
    SelectObject(dc, old);
    EndPaint(window, &paint);
}

static LRESULT CALLBACK window_proc(HWND window, UINT event, WPARAM a, LPARAM b) {
    switch (event) {
    case WM_PAINT: draw(window); return 0;
    case WM_TIMER:
        if (a == FRAME_TIMER) InvalidateRect(window, NULL, FALSE);
        if (a == 2) PostMessageW(window, WM_CLOSE, 0, 0);
        return 0;
    case WM_KEYDOWN:
        if ((b & (1L << 30)) == 0) {
            if (a == VK_F6) ++key_down;
            if (a == VK_F7) audio_ok = PlaySoundW(tone, NULL, SND_FILENAME | SND_ASYNC | SND_NODEFAULT);
            if (a == VK_F10) PostMessageW(window, WM_CLOSE, 0, 0);
        }
        return 0;
    case WM_KEYUP: if (a == VK_F6) ++key_up; return 0;
    case WM_LBUTTONDOWN: ++mouse_down; return 0;
    case WM_LBUTTONUP: ++mouse_up; return 0;
    case WM_MOUSEMOVE: ++mouse_moves; return 0;
    case WM_CLOSE: {
        BOOL a_ok = write_save(portable, before_portable + 1, portable_exists);
        BOOL b_ok = write_save(profile, before_profile + 1, profile_exists);
        report_state("closed", a_ok, b_ok);
        KillTimer(window, FRAME_TIMER);
        KillTimer(window, 2);
        DestroyWindow(window);
        PostQuitMessage(a_ok && b_ok ? 0 : 5);
        return 0;
    }
    }
    return DefWindowProcW(window, event, a, b);
}

int WINAPI wWinMain(HINSTANCE instance, HINSTANCE previous, LPWSTR args, int show) {
    WNDCLASSW cls = {0};
    MSG msg;
    HWND window;
    HDC dc;
    HGDIOBJ old;
    WORD glyphs[2] = {0xffff, 0xffff};
    ID3D11Device *device = NULL;
    (void)previous;
    if (!confirm_fixture() || !configure_paths()) return 2;
    if (!read_save(portable, &before_portable, &portable_exists)
        || !read_save(profile, &before_profile, &profile_exists)) return 3;
    auto_close = wcscmp(args, L"--auto-close") == 0;
    title_font = CreateFontW(26, 0, 0, 0, FW_NORMAL, 0, 0, 0, SHIFTJIS_CHARSET,
                            OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH,
                            L"MS Gothic");
    dc = CreateCompatibleDC(NULL);
    old = SelectObject(dc, title_font);
    glyphs_ok = GetGlyphIndicesW(dc, L"日本", 2, glyphs, GGI_MARK_NONEXISTING_GLYPHS) == 2
        && glyphs[0] != 0xffff && glyphs[1] != 0xffff;
    SelectObject(dc, old);
    DeleteDC(dc);
    d3d_result = D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0,
                                   D3D11_SDK_VERSION, &device, &d3d_level, NULL);
    if (device) ID3D11Device_Release(device);
    CoInitializeEx(NULL, COINIT_APARTMENTTHREADED);
    media_open();
    cls.lpfnWndProc = window_proc;
    cls.hInstance = instance;
    cls.hCursor = LoadCursorW(NULL, IDC_ARROW);
    cls.lpszClassName = L"wDeckFixtureMain";
    if (!RegisterClassW(&cls)) return 4;
    window = CreateWindowW(cls.lpszClassName,
        sizeof(void *) == 4 ? L"wDeck Fixture 32 - 日本語" : L"wDeck Fixture 64 - 日本語",
        WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 580, 490, NULL, NULL, instance, NULL);
    if (!window) return 4;
    ShowWindow(window, show);
    UpdateWindow(window);
    if (video_ok) SetTimer(window, FRAME_TIMER, 125, NULL);
    if (auto_close) {
        audio_ok = PlaySoundW(tone, NULL, SND_FILENAME | SND_ASYNC | SND_NODEFAULT);
        SetTimer(window, 2, 2600, NULL);
    }
    report_state("ready", FALSE, FALSE);
    while (GetMessageW(&msg, NULL, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    media_close();
    CoUninitialize();
    if (title_font) DeleteObject(title_font);
    return (int)msg.wParam;
}
