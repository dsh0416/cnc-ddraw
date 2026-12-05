#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <ddraw.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#define CHECK(expr) do { HRESULT hr_ = (expr); if (FAILED(hr_)) { \
    fprintf(stderr, "%s:%d: %s -> 0x%08lx\n", __FILE__, __LINE__, #expr, (unsigned long)hr_); return 1; \
} } while (0)
#define REQUIRE(expr) do { if (!(expr)) { \
    fprintf(stderr, "%s:%d: %s failed (win32=%lu)\n", __FILE__, __LINE__, #expr, GetLastError()); return 1; \
} } while (0)

enum { BLT = 1, FRAME = 2, MAX_RESOURCES = 16 };
typedef enum { FULL_BLIT, REPEAT_PRESENT, PATCH_PRESENT, FLIP_PRESENT } Workload;
typedef HRESULT (WINAPI *CreateFn)(GUID *, IDirectDraw **, IUnknown *);

/* DDRP v1 stores little-endian fields on disk and addresses sources by zero-based index. */
typedef struct {
    uint32_t opcode;
    uint32_t source_id;
} Command;

typedef struct {
    uint32_t width, height, resources, frames, command_count;
    uint16_t *sources[MAX_RESOURCES];
    uint32_t *expected[MAX_RESOURCES];
    uint64_t hashes[MAX_RESOURCES];
    Command *commands;
} Fixture;

typedef struct {
    HWND window;
    IDirectDrawSurface *primary;
    IDirectDrawSurface *destination;
    IDirectDrawSurface *sources[MAX_RESOURCES];
} Surfaces;

static uint64_t hash_bytes(const void *source, size_t size) {
    const uint8_t *bytes = source;
    uint64_t hash = UINT64_C(14695981039346656037);
    for (size_t i = 0; i < size; ++i) {
        hash = (hash ^ bytes[i]) * UINT64_C(1099511628211);
    }
    return hash;
}

static int read_fixture(const wchar_t *path, Fixture *fixture) {
    FILE *file = NULL;
    char magic[4];
    uint32_t header[6];
    REQUIRE(_wfopen_s(&file, path, L"rb") == 0 && file);
    REQUIRE(fread(magic, sizeof(magic), 1, file) == 1 && memcmp(magic, "DDRP", 4) == 0);
    REQUIRE(fread(header, sizeof(header), 1, file) == 1 && header[0] == 1);
    fixture->width = header[1];
    fixture->height = header[2];
    fixture->resources = header[3];
    fixture->frames = header[4];
    fixture->command_count = header[5];
    REQUIRE(fixture->width && fixture->width <= 2048);
    REQUIRE(fixture->height && fixture->height <= 1536);
    REQUIRE(fixture->resources && fixture->resources <= MAX_RESOURCES);
    REQUIRE(fixture->frames && fixture->frames <= 4096);
    REQUIRE(fixture->command_count == fixture->frames * 2);
    const size_t pixels = (size_t)fixture->width * fixture->height;
    for (uint32_t i = 0; i < fixture->resources; ++i) {
        fixture->sources[i] = malloc(pixels * sizeof(uint16_t));
        fixture->expected[i] = malloc(pixels * sizeof(uint32_t));
        REQUIRE(fixture->sources[i] && fixture->expected[i]);
        REQUIRE(fread(fixture->sources[i], sizeof(uint16_t), pixels, file) == pixels);
        for (size_t p = 0; p < pixels; ++p) {
            const uint32_t value = fixture->sources[i][p];
            const uint32_t r = ((value >> 11) & 31) * 255 / 31;
            const uint32_t g = ((value >> 5) & 63) * 255 / 63;
            const uint32_t b = (value & 31) * 255 / 31;
            fixture->expected[i][p] = (r << 16) | (g << 8) | b;
        }
        fixture->hashes[i] = hash_bytes(fixture->expected[i], pixels * sizeof(uint32_t));
    }
    fixture->commands = malloc((size_t)fixture->command_count * sizeof(Command));
    REQUIRE(fixture->commands);
    REQUIRE(fread(fixture->commands, sizeof(Command), fixture->command_count, file) == fixture->command_count);
    REQUIRE(fgetc(file) == EOF && !ferror(file));
    fclose(file);
    for (uint32_t i = 0; i < fixture->command_count; i += 2) {
        REQUIRE(fixture->commands[i].opcode == BLT);
        REQUIRE(fixture->commands[i].source_id < fixture->resources);
        REQUIRE(fixture->commands[i + 1].opcode == FRAME && fixture->commands[i + 1].source_id == 0);
    }
    return 0;
}

static LRESULT CALLBACK window_proc(HWND window, UINT message, WPARAM wparam, LPARAM lparam) {
    if (message == WM_DESTROY) {
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(window, message, wparam, lparam);
}

static HWND create_window(uint32_t width, uint32_t height) {
    WNDCLASSW cls = {0};
    RECT bounds = {0, 0, (LONG)width, (LONG)height};
    const DWORD style = WS_OVERLAPPEDWINDOW;
    cls.lpfnWndProc = window_proc;
    cls.hInstance = GetModuleHandleW(NULL);
    cls.lpszClassName = L"CncDdrawReplay";
    cls.hCursor = LoadCursorW(NULL, (LPCWSTR)IDC_ARROW);
    if (!RegisterClassW(&cls) || !AdjustWindowRect(&bounds, style, FALSE)) return NULL;
    HWND window = CreateWindowExW(
        0, cls.lpszClassName, L"cnc-ddraw replay", style, CW_USEDEFAULT, CW_USEDEFAULT,
        bounds.right - bounds.left, bounds.bottom - bounds.top, NULL, NULL, cls.hInstance, NULL
    );
    if (window) {
        ShowWindow(window, SW_SHOW);
        UpdateWindow(window);
    }
    return window;
}

static int create_offscreen(
    IDirectDraw *draw, uint32_t w, uint32_t h, uint32_t bits, IDirectDrawSurface **out
) {
    DDSURFACEDESC desc = {0};
    desc.dwSize = sizeof(desc);
    desc.dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT | DDSD_PIXELFORMAT;
    desc.dwWidth = w;
    desc.dwHeight = h;
    desc.ddsCaps.dwCaps = DDSCAPS_OFFSCREENPLAIN | DDSCAPS_SYSTEMMEMORY;
    desc.ddpfPixelFormat.dwSize = sizeof(desc.ddpfPixelFormat);
    desc.ddpfPixelFormat.dwFlags = DDPF_RGB;
    desc.ddpfPixelFormat.dwRGBBitCount = bits;
    desc.ddpfPixelFormat.dwRBitMask = bits == 16 ? 0xf800 : 0xff0000;
    desc.ddpfPixelFormat.dwGBitMask = bits == 16 ? 0x07e0 : 0x00ff00;
    desc.ddpfPixelFormat.dwBBitMask = bits == 16 ? 0x001f : 0x0000ff;
    CHECK(IDirectDraw_CreateSurface(draw, &desc, out, NULL));
    return 0;
}

static int initialize_surfaces(IDirectDraw *draw, const Fixture *fixture, HWND window, Workload workload,
                               Surfaces *surfaces) {
    surfaces->window = window;
    if (window || workload != FULL_BLIT) {
        DDSURFACEDESC desc = {0};
        DDSCAPS caps = {DDSCAPS_BACKBUFFER};
        if (window) CHECK(IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_NORMAL));
        CHECK(IDirectDraw_SetDisplayMode(draw, fixture->width, fixture->height, 32));
        desc.dwSize = sizeof(desc);
        desc.dwFlags = DDSD_CAPS | DDSD_BACKBUFFERCOUNT;
        desc.ddsCaps.dwCaps = DDSCAPS_PRIMARYSURFACE | DDSCAPS_FLIP | DDSCAPS_COMPLEX;
        desc.dwBackBufferCount = 1;
        CHECK(IDirectDraw_CreateSurface(draw, &desc, &surfaces->primary, NULL));
        CHECK(IDirectDrawSurface_GetAttachedSurface(surfaces->primary, &caps, &surfaces->destination));
    } else {
        REQUIRE(create_offscreen(draw, fixture->width, fixture->height, 32, &surfaces->destination) == 0);
    }
    for (uint32_t i = 0; i < fixture->resources; ++i) {
        DDSURFACEDESC lock = {0};
        REQUIRE(create_offscreen(draw, fixture->width, fixture->height, 16, &surfaces->sources[i]) == 0);
        lock.dwSize = sizeof(lock);
        CHECK(IDirectDrawSurface_Lock(surfaces->sources[i], NULL, &lock, DDLOCK_WAIT, NULL));
        const size_t row_bytes = fixture->width * sizeof(uint16_t);
        REQUIRE(lock.lPitch >= (LONG)row_bytes);
        for (uint32_t y = 0; y < fixture->height; ++y) {
            memcpy((BYTE *)lock.lpSurface + y * lock.lPitch, fixture->sources[i] + y * fixture->width, row_bytes);
        }
        CHECK(IDirectDrawSurface_Unlock(surfaces->sources[i], lock.lpSurface));
    }
    return 0;
}

static int verify_frame(const Fixture *fixture, IDirectDrawSurface *target, uint32_t source_id, uint64_t *hash) {
    DDSURFACEDESC lock = {0};
    lock.dwSize = sizeof(lock);
    CHECK(IDirectDrawSurface_Lock(target, NULL, &lock, DDLOCK_WAIT | DDLOCK_READONLY, NULL));
    const size_t row_bytes = fixture->width * sizeof(uint32_t);
    REQUIRE(lock.lPitch >= (LONG)row_bytes && lock.ddpfPixelFormat.dwRGBBitCount == 32);
    for (uint32_t y = 0; y < fixture->height; ++y) {
        REQUIRE(memcmp((const BYTE *)lock.lpSurface + y * lock.lPitch,
                       fixture->expected[source_id] + y * fixture->width, row_bytes) == 0);
    }
    CHECK(IDirectDrawSurface_Unlock(target, lock.lpSurface));
    *hash = (*hash ^ fixture->hashes[source_id]) * UINT64_C(1099511628211);
    return 0;
}

static int pump_messages(void) {
    MSG message;
    while (PeekMessageW(&message, NULL, 0, 0, PM_REMOVE)) {
        REQUIRE(message.message != WM_QUIT);
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
    return 0;
}

enum { PATCH_SIZE = 32 };

static int prepare_present_workload(Fixture *fixture, const Surfaces *surfaces, Workload workload) {
    CHECK(IDirectDrawSurface_Blt(surfaces->primary, NULL, surfaces->sources[0], NULL, DDBLT_WAIT, NULL));
    if (workload == REPEAT_PRESENT) return 0;
    REQUIRE(fixture->resources >= 2);
    if (workload == FLIP_PRESENT) {
        CHECK(IDirectDrawSurface_Blt(surfaces->destination, NULL, surfaces->sources[1], NULL, DDBLT_WAIT, NULL));
        return 0;
    }
    REQUIRE(fixture->width >= PATCH_SIZE && fixture->height >= PATCH_SIZE);
    // The second expected image differs from image zero only inside the patch.
    for (uint32_t y = 0; y < fixture->height; ++y) {
        uint32_t x = y < PATCH_SIZE ? PATCH_SIZE : 0;
        size_t offset = (size_t)y * fixture->width + x;
        memcpy(fixture->expected[1] + offset, fixture->expected[0] + offset,
               (fixture->width - x) * sizeof(uint32_t));
    }
    fixture->hashes[1] = hash_bytes(fixture->expected[1], (size_t)fixture->width * fixture->height * sizeof(uint32_t));
    return 0;
}

static int replay(const Fixture *fixture, const Surfaces *surfaces, IDirectDraw *draw, Workload workload,
                  unsigned repeats, uint64_t *verify) {
    RECT patch = {0, 0, PATCH_SIZE, PATCH_SIZE};
    for (unsigned n = 0; n < repeats; ++n) {
        for (uint32_t i = 0; i < fixture->frames; ++i) {
            uint32_t source_id;
            if (workload == FULL_BLIT) {
                // read_fixture validates one BLT followed by one FRAME per pair.
                source_id = fixture->commands[2 * i].source_id;
                CHECK(IDirectDrawSurface_Blt(surfaces->destination, NULL,
                                             surfaces->sources[source_id], NULL, DDBLT_WAIT, NULL));
                if (verify) REQUIRE(verify_frame(fixture, surfaces->destination, source_id, verify) == 0);
                if (surfaces->window) {
                    REQUIRE(pump_messages() == 0);
                    CHECK(IDirectDrawSurface_Flip(surfaces->primary, NULL, DDFLIP_WAIT));
                }
                continue;
            }

            if (surfaces->window) REQUIRE(pump_messages() == 0);
            source_id = workload == REPEAT_PRESENT ? 0 : (n * fixture->frames + i + 1) % 2;
            if (workload == PATCH_PRESENT)
                CHECK(IDirectDrawSurface_Blt(surfaces->primary, &patch,
                                             surfaces->sources[source_id], &patch, DDBLT_WAIT, NULL));
            if (workload == FLIP_PRESENT)
                CHECK(IDirectDrawSurface_Flip(surfaces->primary, NULL, DDFLIP_WAIT));
            else
                CHECK(IDirectDraw_FlipToGDISurface(draw));
            if (verify) REQUIRE(verify_frame(fixture, surfaces->primary, source_id, verify) == 0);
        }
    }
    return 0;
}

int wmain(int argc, wchar_t **argv) {
    Fixture fixture = {0};
    Surfaces surfaces = {0};
    IDirectDraw *draw = NULL;
    HWND window = NULL;
    LARGE_INTEGER freq, start, end;
    wchar_t dll_path[MAX_PATH], *base;
    uint64_t verification_hash = UINT64_C(14695981039346656037);
    if (argc < 3 || argc > 5 || (wcscmp(argv[1], L"cpu") && wcscmp(argv[1], L"present"))) {
        fputs("Usage: replay.exe cpu|present fixture.ddrp [repeats [static|patch|flip]]\n", stderr);
        return 1;
    }
    unsigned repeats = 8;
    if (argc >= 4) {
        wchar_t *argument_end;
        const unsigned long count = wcstoul(argv[3], &argument_end, 10);
        REQUIRE(argument_end != argv[3] && *argument_end == L'\0' && count > 0 && count <= 1024);
        repeats = (unsigned)count;
    }
    Workload workload = FULL_BLIT;
    if (argc == 5) {
        if (!wcscmp(argv[4], L"static")) workload = REPEAT_PRESENT;
        else if (!wcscmp(argv[4], L"patch")) workload = PATCH_PRESENT;
        else if (!wcscmp(argv[4], L"flip")) workload = FLIP_PRESENT;
        else { fputs("Unknown workload. Use static, patch or flip.\n", stderr); return 1; }
    }
    REQUIRE(sizeof(void *) == 4 && sizeof(Command) == 8);
    REQUIRE(read_fixture(argv[2], &fixture) == 0);
    const DWORD path_len = GetModuleFileNameW(NULL, dll_path, MAX_PATH);
    REQUIRE(path_len && path_len < MAX_PATH);
    base = wcsrchr(dll_path, L'\\');
    REQUIRE(base && (size_t)(base - dll_path) + 11 < MAX_PATH);
    REQUIRE(wcscpy_s(base + 1, MAX_PATH - (size_t)(base + 1 - dll_path), L"ddraw.dll") == 0);
    HMODULE dll = LoadLibraryW(dll_path);
    REQUIRE(dll);
    CreateFn create = (CreateFn)GetProcAddress(dll, "DirectDrawCreate");
    REQUIRE(create);
    if (wcscmp(argv[1], L"present") == 0) {
        window = create_window(fixture.width, fixture.height);
        REQUIRE(window);
    }
    CHECK(create(NULL, &draw, NULL));
    REQUIRE(initialize_surfaces(draw, &fixture, window, workload, &surfaces) == 0);
    if (workload != FULL_BLIT) REQUIRE(prepare_present_workload(&fixture, &surfaces, workload) == 0);
    REQUIRE(replay(&fixture, &surfaces, draw, workload, 1, &verification_hash) == 0);
    REQUIRE(replay(&fixture, &surfaces, draw, workload, 2, NULL) == 0);
    REQUIRE(QueryPerformanceFrequency(&freq));
    REQUIRE(QueryPerformanceCounter(&start));
    REQUIRE(replay(&fixture, &surfaces, draw, workload, repeats, NULL) == 0);
    REQUIRE(QueryPerformanceCounter(&end));
    const double seconds = (double)(end.QuadPart - start.QuadPart) / (double)freq.QuadPart;
    printf("mode,verified_frames,sequence_hash,timed_frames,elapsed_ms,frames_per_second\n");
    printf("%s", window ? "present" : "cpu");
    if (argc == 5) printf("-%ls", argv[4]);
    printf(",%u,%016llx,%u,%.3f,%.2f\n", fixture.frames,
           (unsigned long long)verification_hash, fixture.frames * repeats, seconds * 1000.0,
           (double)(fixture.frames * repeats) / seconds);
    IDirectDrawSurface_Release(surfaces.destination);
    for (uint32_t i = 0; i < fixture.resources; ++i) {
        IDirectDrawSurface_Release(surfaces.sources[i]);
        free(fixture.sources[i]);
        free(fixture.expected[i]);
    }
    free(fixture.commands);
    if (surfaces.primary) IDirectDrawSurface_Release(surfaces.primary);
    if (window) CHECK(IDirectDraw_RestoreDisplayMode(draw));
    IDirectDraw_Release(draw);
    if (window) DestroyWindow(window);
    FreeLibrary(dll);
    return 0;
}
