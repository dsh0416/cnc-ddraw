// Build this as x86 against the platform SDK. Load the DLL beside the test exe.
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <initguid.h>
#include <ddraw.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>

#define CHECK(expr) do { HRESULT hr_ = (expr); if (FAILED(hr_)) { \
    fprintf(stderr, "%s:%d: %s -> 0x%08lx\n", __FILE__, __LINE__, #expr, (unsigned long)hr_); return 1; \
} } while (0)
#define REQUIRE(expr) do { if (!(expr)) { \
    fprintf(stderr, "%s:%d: %s failed\n", __FILE__, __LINE__, #expr); return 1; \
} } while (0)

typedef HRESULT (WINAPI *CreateFn)(GUID *, IDirectDraw **, IUnknown *);
typedef HRESULT (WINAPI *CreateExFn)(GUID *, void **, REFIID, IUnknown *);
typedef HRESULT (WINAPI *CreateClipperFn)(DWORD, IDirectDrawClipper **, IUnknown *);
typedef DWORD (WINAPI *ThreadLockFn)(void);
typedef DWORD (WINAPI *SysmemFn)(DWORD);
typedef HRESULT (WINAPI *ParseCmdFn)(void *, void **);
typedef DWORD (WINAPI *InternalLockFn)(DWORD, DWORD);
typedef DWORD (WINAPI *InternalUnlockFn)(DWORD);
typedef BOOL (__cdecl *IsWindowedFn)(void);
typedef void (__cdecl *EnableZoomFn)(void);
typedef FARPROC (WINAPI *DdGetProcAddressFn)(HMODULE, LPCSTR);
typedef HRESULT (WINAPI *DllGetClassObjectFn)(REFCLSID, REFIID, void **);
typedef HRESULT (WINAPI *DllCanUnloadNowFn)(void);
typedef BOOL (WINAPI *GetClientRectFn)(HWND, LPRECT);
typedef BOOL (WINAPI *GetWindowRectFn)(HWND, LPRECT);
typedef BOOL (WINAPI *ScreenToClientFn)(HWND, LPPOINT);
typedef BOOL (WINAPI *GetCursorPosFn)(LPPOINT);
typedef BOOL (WINAPI *SetCursorPosFn)(int, int);
typedef HWND (WINAPI *WindowFromPointFn)(POINT);
typedef BOOL (WINAPI *SetWindowPosFn)(HWND, HWND, int, int, int, int, UINT);
typedef BOOL (WINAPI *MoveWindowFn)(HWND, int, int, int, int, BOOL);
typedef LONG (WINAPI *SetWindowLongAFn)(HWND, int, LONG);
typedef LONG (WINAPI *SetWindowLongWFn)(HWND, int, LONG);
typedef int (WINAPI *GetSystemMetricsFn)(int);
typedef BOOL (WINAPI *ShowWindowFn)(HWND, int);
typedef BOOL (WINAPI *EnumDisplaySettingsAFn)(LPCSTR, DWORD, DEVMODEA *);
typedef LONG (WINAPI *ChangeDisplaySettingsAFn)(DEVMODEA *, DWORD);

typedef struct {
    unsigned wm_size_count;
    int last_size_w;
    int last_size_h;
    int last_disp_bpp;
    int last_disp_w;
    int last_disp_h;
    int monitor_w;
    int monitor_h;
    BOOL saw_unexpected_monitor_size;
} YrWndState;

static YrWndState g_yr_state;

static LRESULT CALLBACK yr_lifecycle_wndproc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    if (msg == WM_SIZE) {
        int w = LOWORD(lp);
        int h = HIWORD(lp);
        g_yr_state.wm_size_count++;
        g_yr_state.last_size_w = w;
        g_yr_state.last_size_h = h;
        if (w == g_yr_state.monitor_w && h == g_yr_state.monitor_h) {
            g_yr_state.saw_unexpected_monitor_size = TRUE;
        }
        return 0;
    }
    if (msg == WM_DISPLAYCHANGE) {
        g_yr_state.last_disp_bpp = (int)wp;
        g_yr_state.last_disp_w = LOWORD(lp);
        g_yr_state.last_disp_h = HIWORD(lp);
        return 0;
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

static HRESULT WINAPI count_modes_cb(DDSURFACEDESC2 *desc, void *ctx) {
    unsigned *count = (unsigned *)ctx;
    if (desc->dwFlags & DDSD_REFRESHRATE) {
        (*count)++;
    }
    return DDENUMRET_OK;
}

static HRESULT WINAPI count_surfaces_cb(IDirectDrawSurface7 *surf, DDSURFACEDESC2 *desc, void *ctx) {
    unsigned *count = (unsigned *)ctx;
    (void)desc;
    (*count)++;
    IDirectDrawSurface7_Release(surf);
    return DDENUMRET_OK;
}

static unsigned count_present_windows(HWND owner) {
    unsigned count = 0;
    HWND window = NULL;
    while ((window = FindWindowExW(NULL, window, L"CncDdrawWgpuPresent", NULL))) {
        if (GetWindow(window, GW_OWNER) == owner) {
            ++count;
        }
    }
    return count;
}

static int exercise(IDirectDraw *draw, unsigned depth) {
    DDSURFACEDESC desc = {0}, lock = {0};
    IDirectDrawSurface *front = NULL, *back = NULL;
    IDirectDrawPalette *palette = NULL;
    DDSCAPS caps = {DDSCAPS_BACKBUFFER};
    DDBLTFX fx = {0};
    PALETTEENTRY colors[256] = {{0}};
    const unsigned width = 321, height = 201, bytes = depth / 8;
    const DWORD color = depth == 8 ? 77 : depth == 16 ? 0xf800 : 0x00204080;
    unsigned i;

    CHECK(IDirectDraw_SetDisplayMode(draw, width, height, depth));
    desc.dwSize = sizeof(desc);
    desc.dwFlags = DDSD_CAPS | DDSD_BACKBUFFERCOUNT;
    desc.ddsCaps.dwCaps = DDSCAPS_PRIMARYSURFACE | DDSCAPS_FLIP | DDSCAPS_COMPLEX;
    desc.dwBackBufferCount = 1;
    CHECK(IDirectDraw_CreateSurface(draw, &desc, &front, NULL));
    CHECK(IDirectDrawSurface_GetAttachedSurface(front, &caps, &back));
    if (depth == 8) {
        const DWORD palette_caps = DDPCAPS_8BIT | DDPCAPS_ALLOW256;
        IDirectDrawPalette *legacy_palette = NULL;
        PALETTEENTRY readback[256] = {{0}};
        DWORD reported_caps = 0;
        colors[color].peRed = 200;
        colors[255] = (PALETTEENTRY){255, 255, 255, 0};
        // Road Rash passes the original binary value of DDPCAPS_INITIALIZE.
        CHECK(IDirectDraw_CreatePalette(draw, palette_caps | 0x08, colors, &legacy_palette, NULL));
        CHECK(IDirectDrawPalette_GetCaps(legacy_palette, &reported_caps));
        REQUIRE(reported_caps == palette_caps);
        CHECK(IDirectDrawPalette_GetEntries(legacy_palette, 0, 0, 256, readback));
        REQUIRE(memcmp(readback, colors, sizeof(colors)) == 0);
        IDirectDrawPalette_Release(legacy_palette);
        CHECK(IDirectDraw_CreatePalette(draw, palette_caps, colors, &palette, NULL));
        CHECK(IDirectDrawSurface_SetPalette(front, palette));
    }

    fx.dwSize = sizeof(fx);
    fx.dwFillColor = color;
    CHECK(IDirectDrawSurface_Blt(back, NULL, NULL, NULL, DDBLT_COLORFILL, &fx));
    lock.dwSize = sizeof(lock);
    if (depth == 8) {
        HDC dc = NULL;
        RECT text = {9, 9, 60, 40};
        CHECK(IDirectDrawSurface_GetDC(back, &dc));
        REQUIRE(SetBkMode(dc, TRANSPARENT));
        REQUIRE(SetTextColor(dc, RGB(0, 0, 0)) != CLR_INVALID);
        REQUIRE(DrawTextA(dc, "15", 2, &text, DT_SINGLELINE));
        OffsetRect(&text, -1, -1);
        REQUIRE(SetTextColor(dc, RGB(255, 255, 255)) != CLR_INVALID);
        REQUIRE(DrawTextA(dc, "15", 2, &text, DT_SINGLELINE));
        CHECK(IDirectDrawSurface_ReleaseDC(back, dc));
    } else if (depth == 16) {
        HDC dc = NULL;
        CHECK(IDirectDrawSurface_GetDC(back, &dc));
        REQUIRE(GetPixel(dc, 0, 0) == RGB(255, 0, 0));
        REQUIRE(SetPixelV(dc, 1, 1, RGB(0, 0, 255)));
        REQUIRE(FAILED(IDirectDrawSurface_Lock(back, NULL, &lock, 0, NULL)));
        REQUIRE(FAILED(IDirectDrawSurface_Flip(front, NULL, 0)));
        CHECK(IDirectDrawSurface_ReleaseDC(back, dc));
    }
    CHECK(IDirectDrawSurface_Lock(back, NULL, &lock, 0, NULL));
    REQUIRE(lock.lPitch >= (LONG)(width * bytes));
    REQUIRE(lock.ddpfPixelFormat.dwRGBBitCount == depth);
    if (depth == 8) {
        // An RGB foreground drawn by GDI must reach the indexed back buffer.
        unsigned y;
        BOOL white = FALSE;
        for (y = 8; y < 40 && !white; ++y) {
            white = memchr((BYTE *)lock.lpSurface + y * lock.lPitch + 8, 255, 52) != NULL;
        }
        REQUIRE(white);
    } else if (depth == 16) {
        WORD value;
        memcpy(&value, (BYTE *)lock.lpSurface + lock.lPitch + 2, sizeof(value));
        REQUIRE(value == 0x001f);
    }
    REQUIRE(memcmp((BYTE *)lock.lpSurface + (height - 1) * lock.lPitch + (width - 1) * bytes,
                   &color, bytes) == 0);
    REQUIRE(FAILED(IDirectDrawSurface_Flip(front, NULL, 0)));
    for (i = 0; i < width; ++i) {
        memset((BYTE *)lock.lpSurface + i * bytes, 0xff, bytes);
    }
    CHECK(IDirectDrawSurface_Unlock(back, lock.lpSurface));
    CHECK(IDirectDrawSurface_Flip(front, NULL, DDFLIP_WAIT));
    CHECK(IDirectDrawSurface_Lock(front, NULL, &lock, 0, NULL));
    REQUIRE(((BYTE *)lock.lpSurface)[0] == 0xff);
    REQUIRE(memcmp((BYTE *)lock.lpSurface + lock.lPitch, &color, bytes) == 0);
    CHECK(IDirectDrawSurface_Unlock(front, lock.lpSurface));
    // Road Rash uses BeginPaint's physical dirty rectangle for a logical surface.
    // Both source and destination can overrun. Clipping must keep the copy 1:1.
    {
        RECT paint = {0, 0, 3840, 2160};
        const DWORD marker = 42;
        CHECK(IDirectDrawSurface_Lock(front, NULL, &lock, 0, NULL));
        memcpy((BYTE *)lock.lpSurface + bytes, &marker, bytes);
        CHECK(IDirectDrawSurface_Unlock(front, lock.lpSurface));
        CHECK(IDirectDrawSurface_BltFast(back, width - 2, height - 2, front, &paint, DDBLTFAST_WAIT));
        CHECK(IDirectDrawSurface_Lock(back, NULL, &lock, 0, NULL));
        BYTE *row = (BYTE *)lock.lpSurface + (height - 2) * lock.lPitch + (width - 2) * bytes;
        REQUIRE(row[0] == 0xff);
        REQUIRE(memcmp(row + bytes, &marker, bytes) == 0);
        REQUIRE(memcmp(row + lock.lPitch, &color, bytes) == 0);
        CHECK(IDirectDrawSurface_Unlock(back, lock.lpSurface));
    }
    if (palette) {
        PALETTEENTRY readback;
        RGBQUAD entry;
        HDC dc = NULL;
        IDirectDrawPalette *back_palette = NULL;
        colors[color].peBlue = 128;
        CHECK(IDirectDrawPalette_SetEntries(palette, 0, color, 1, colors + color));
        CHECK(IDirectDrawPalette_GetEntries(palette, 0, color, 1, &readback));
        REQUIRE(readback.peBlue == 128);
        CHECK(IDirectDrawSurface_GetDC(back, &dc));
        REQUIRE(GetDIBColorTable(dc, color, 1, &entry) == 1 && entry.rgbBlue == 128);
        CHECK(IDirectDrawSurface_ReleaseDC(back, dc));
        colors[color].peBlue = 64;
        CHECK(IDirectDraw_CreatePalette(draw, DDPCAPS_8BIT | DDPCAPS_ALLOW256, colors, &back_palette, NULL));
        CHECK(IDirectDrawSurface_SetPalette(back, back_palette));
        IDirectDrawPalette_Release(back_palette);
        CHECK(IDirectDrawSurface_GetDC(back, &dc));
        REQUIRE(GetDIBColorTable(dc, color, 1, &entry) == 1 && entry.rgbBlue == 64);
        CHECK(IDirectDrawSurface_ReleaseDC(back, dc));
        CHECK(IDirectDrawSurface_SetPalette(back, NULL));
        IDirectDrawPalette_Release(palette);
    }
    // Move the first row down using an overlapping self-blit.
    {
        RECT source = {0, 0, 2, 2};
        CHECK(IDirectDrawSurface_BltFast(front, 0, 1, front, &source, 0));
        CHECK(IDirectDrawSurface_Lock(front, NULL, &lock, 0, NULL));
        REQUIRE(((BYTE *)lock.lpSurface)[lock.lPitch] == 0xff);
        REQUIRE(memcmp((BYTE *)lock.lpSurface + lock.lPitch * 2, &color, bytes) == 0);
        CHECK(IDirectDrawSurface_Unlock(front, lock.lpSurface));
    }
    IDirectDrawSurface_Release(back);
    IDirectDrawSurface_Release(front);
    printf("passed %u-bit surfaces\n", depth);
    return 0;
}

static int exercise_interfaces(HMODULE dll, HWND window) {
    CreateExFn create_ex = (CreateExFn)GetProcAddress(dll, "DirectDrawCreateEx");
    CreateClipperFn create_clipper = (CreateClipperFn)GetProcAddress(dll, "DirectDrawCreateClipper");
    IDirectDraw7 *dd7 = NULL;
    IDirectDraw4 *dd4 = NULL;
    IDirectDraw2 *dd2 = NULL;
    IDirectDraw *dd1 = NULL;
    IDirectDrawSurface7 *surf7 = NULL, *from_dc = NULL;
    IDirectDrawSurface4 *surf4 = NULL;
    IDirectDrawSurface3 *surf3 = NULL;
    IDirectDrawSurface2 *surf2 = NULL;
    IDirectDrawGammaControl *gamma = NULL;
    IDirectDrawClipper *clipper = NULL, *standalone_clipper = NULL, *attached_clipper = NULL;
    DDSURFACEDESC2 desc2 = {0}, lock2 = {0};
    DDSCAPS2 caps2 = {DDSCAPS_OFFSCREENPLAIN};
    DDDEVICEIDENTIFIER2 devid2 = {0};
    DDGAMMARAMP ramp = {0}, ramp_out = {0};
    DDBLTFX fx = {0};
    DWORD total = 0, free_mem = 0, uniq1 = 0, uniq2 = 0, prio = 0, lod = 0;
    void *dd_iface = NULL;
    HDC dc = NULL;
    GUID tag = {0x11223344, 0x5566, 0x7788, {1, 2, 3, 4, 5, 6, 7, 8}};
    DWORD payload = 0xdeadbeef, payload_out = 0, payload_size = sizeof(payload_out);
    struct {
        RGNDATAHEADER hdr;
        RECT rc;
    } rgn;

    REQUIRE(create_ex && create_clipper);
    CHECK(create_clipper(0, &standalone_clipper, NULL));
    REQUIRE(IDirectDrawClipper_Release(standalone_clipper) == 0);

    CHECK(create_ex(NULL, (void **)&dd7, &IID_IDirectDraw7, NULL));
    CHECK(IDirectDraw7_QueryInterface(dd7, &IID_IDirectDraw4, (void **)&dd4));
    CHECK(IDirectDraw7_QueryInterface(dd7, &IID_IDirectDraw2, (void **)&dd2));
    CHECK(IDirectDraw7_QueryInterface(dd7, &IID_IDirectDraw, (void **)&dd1));
    CHECK(IDirectDraw7_TestCooperativeLevel(dd7));
    CHECK(IDirectDraw7_RestoreAllSurfaces(dd7));
    CHECK(IDirectDraw7_GetDeviceIdentifier(dd7, &devid2, 0));
    REQUIRE(strcmp(devid2.szDriver, "ddraw.dll") == 0);
    CHECK(IDirectDraw7_GetAvailableVidMem(dd7, &caps2, &total, &free_mem));
    REQUIRE(total > 0 && free_mem <= total);
    CHECK(IDirectDraw7_SetDisplayMode(dd7, 64, 64, 32, 60, 0));
    if (window) {
        CHECK(IDirectDraw7_SetCooperativeLevel(
            dd7, window, DDSCL_NORMAL | DDSCL_NOWINDOWCHANGES | DDSCL_FPUSETUP));
    }

    desc2.dwSize = sizeof(desc2);
    desc2.dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT;
    desc2.ddsCaps.dwCaps = DDSCAPS_OFFSCREENPLAIN;
    desc2.dwWidth = 16;
    desc2.dwHeight = 16;
    CHECK(IDirectDraw7_CreateSurface(dd7, &desc2, &surf7, NULL));
    CHECK(IDirectDrawSurface7_QueryInterface(surf7, &IID_IDirectDrawSurface4, (void **)&surf4));
    CHECK(IDirectDrawSurface7_QueryInterface(surf7, &IID_IDirectDrawSurface3, (void **)&surf3));
    CHECK(IDirectDrawSurface7_QueryInterface(surf7, &IID_IDirectDrawSurface2, (void **)&surf2));
    CHECK(IDirectDrawSurface7_QueryInterface(surf7, &IID_IDirectDrawGammaControl, (void **)&gamma));

    // Clipper: clip list + clipped colorfill Blt.
    CHECK(IDirectDraw7_CreateClipper(dd7, 0, &clipper, NULL));
    rgn.hdr.dwSize = sizeof(RGNDATAHEADER);
    rgn.hdr.iType = RDH_RECTANGLES;
    rgn.hdr.nCount = 1;
    rgn.hdr.nRgnSize = sizeof(RECT);
    rgn.hdr.rcBound.left = 2;
    rgn.hdr.rcBound.top = 2;
    rgn.hdr.rcBound.right = 6;
    rgn.hdr.rcBound.bottom = 6;
    rgn.rc = rgn.hdr.rcBound;
    CHECK(IDirectDrawClipper_SetClipList(clipper, (RGNDATA *)&rgn, 0));
    CHECK(IDirectDrawSurface7_SetClipper(surf7, clipper));
    CHECK(IDirectDrawSurface7_GetClipper(surf7, &attached_clipper));
    REQUIRE(attached_clipper == clipper);
    IDirectDrawClipper_Release(attached_clipper);

    fx.dwSize = sizeof(fx);
    fx.dwFillColor = 0x00112233;
    CHECK(IDirectDrawSurface7_Blt(surf7, NULL, NULL, NULL, DDBLT_COLORFILL, &fx));
    lock2.dwSize = sizeof(lock2);
    CHECK(IDirectDrawSurface7_Lock(surf7, NULL, &lock2, 0, NULL));
    REQUIRE(((DWORD *)lock2.lpSurface)[0] == 0);
    REQUIRE(*(DWORD *)((BYTE *)lock2.lpSurface + 2 * lock2.lPitch + 2 * 4) == 0x00112233);
    CHECK(IDirectDrawSurface7_Unlock(surf7, NULL));

    // Gamma control.
    CHECK(IDirectDrawGammaControl_GetGammaRamp(gamma, 0, &ramp));
    REQUIRE(ramp.red[255] == 0xffff && ramp.red[0] == 0);
    ramp.red[10] = 0x4321;
    CHECK(IDirectDrawGammaControl_SetGammaRamp(gamma, 0, &ramp));
    CHECK(IDirectDrawGammaControl_GetGammaRamp(gamma, 0, &ramp_out));
    REQUIRE(ramp_out.red[10] == 0x4321);

    // GetSurfaceFromDC + GetDDInterface + PrivateData + Uniqueness + Priority + LOD.
    CHECK(IDirectDrawSurface7_GetDC(surf7, &dc));
    CHECK(IDirectDraw7_GetSurfaceFromDC(dd7, dc, &from_dc));
    REQUIRE(from_dc != NULL);
    IDirectDrawSurface7_Release(from_dc);
    CHECK(IDirectDrawSurface7_ReleaseDC(surf7, dc));

    CHECK(IDirectDrawSurface7_GetDDInterface(surf7, &dd_iface));
    REQUIRE(dd_iface != NULL);
    IUnknown_Release((IUnknown *)dd_iface);

    CHECK(IDirectDrawSurface7_PageLock(surf7, 0));
    CHECK(IDirectDrawSurface7_PageUnlock(surf7, 0));
    CHECK(IDirectDrawSurface7_GetUniquenessValue(surf7, &uniq1));
    CHECK(IDirectDrawSurface7_ChangeUniquenessValue(surf7));
    CHECK(IDirectDrawSurface7_GetUniquenessValue(surf7, &uniq2));
    REQUIRE(uniq2 != uniq1);
    CHECK(IDirectDrawSurface7_SetPriority(surf7, 42));
    CHECK(IDirectDrawSurface7_GetPriority(surf7, &prio));
    REQUIRE(prio == 42);
    CHECK(IDirectDrawSurface7_SetLOD(surf7, 3));
    CHECK(IDirectDrawSurface7_GetLOD(surf7, &lod));
    REQUIRE(lod == 3);
    CHECK(IDirectDrawSurface7_SetPrivateData(surf7, &tag, &payload, sizeof(payload), 0));
    CHECK(IDirectDrawSurface7_GetPrivateData(surf7, &tag, &payload_out, &payload_size));
    REQUIRE(payload_out == payload && payload_size == sizeof(payload));
    CHECK(IDirectDrawSurface7_FreePrivateData(surf7, &tag));
    REQUIRE(FAILED(IDirectDrawSurface7_GetPrivateData(surf7, &tag, &payload_out, &payload_size)));

    IDirectDrawClipper_Release(clipper);
    IDirectDrawGammaControl_Release(gamma);
    IDirectDrawSurface2_Release(surf2);
    IDirectDrawSurface3_Release(surf3);
    IDirectDrawSurface4_Release(surf4);
    IDirectDrawSurface7_Release(surf7);
    IDirectDraw_Release(dd1);
    IDirectDraw2_Release(dd2);
    IDirectDraw4_Release(dd4);
    REQUIRE(IDirectDraw7_Release(dd7) == 0);
    puts("passed DD2/4/7, Surface2/3/4/7, Clipper & GammaControl");
    return 0;
}

static int exercise_compat(HMODULE dll) {
    CreateExFn create_ex = (CreateExFn)GetProcAddress(dll, "DirectDrawCreateEx");
    IDirectDraw7 *dd7 = NULL;
    IDirectDrawSurface7 *primary = NULL, *back1 = NULL, *back2 = NULL, *gdi = NULL;
    IDirectDrawSurface7 *off = NULL, *dup = NULL, *extra = NULL, *overlay = NULL;
    DDSURFACEDESC2 desc = {0}, lock = {0};
    DDSCAPS2 back_caps = {DDSCAPS_BACKBUFFER};
    DDBLTFX fx = {0};
    DDBLTBATCH batch = {0};
    BOOL in_vb = FALSE;
    DWORD scanline = 0;
    LONG ox = 0, oy = 0;
    unsigned mode_count = 0, surf_count = 0;
    HRESULT hr;

    CHECK(create_ex(NULL, (void **)&dd7, &IID_IDirectDraw7, NULL));
    CHECK(IDirectDraw7_SetDisplayMode(dd7, 32, 32, 32, 60, 0));

    // EnumDisplayModes with refresh rates flag.
    CHECK(IDirectDraw7_EnumDisplayModes(
        dd7, DDEDM_REFRESHRATES | DDEDM_STANDARDVGAMODES, NULL, &mode_count, count_modes_cb));
    REQUIRE(mode_count > 0);

    // VBlank & ScanLine queries.
    CHECK(IDirectDraw7_GetVerticalBlankStatus(dd7, &in_vb));
    hr = IDirectDraw7_GetScanLine(dd7, &scanline);
    REQUIRE(SUCCEEDED(hr) || hr == DDERR_VERTICALBLANKINPROGRESS);
    CHECK(IDirectDraw7_WaitForVerticalBlank(dd7, DDWAITVB_BLOCKBEGIN, NULL));

    // Triple buffering (2 backbuffers) + video memory caps.
    desc.dwSize = sizeof(desc);
    desc.dwFlags = DDSD_CAPS | DDSD_BACKBUFFERCOUNT;
    desc.ddsCaps.dwCaps =
        DDSCAPS_PRIMARYSURFACE | DDSCAPS_FLIP | DDSCAPS_COMPLEX | DDSCAPS_VIDEOMEMORY;
    desc.dwBackBufferCount = 2;
    CHECK(IDirectDraw7_CreateSurface(dd7, &desc, &primary, NULL));
    CHECK(IDirectDrawSurface7_GetAttachedSurface(primary, &back_caps, &back1));
    CHECK(IDirectDrawSurface7_GetAttachedSurface(back1, &back_caps, &back2));

    // Fill front=1, back1=2, back2=3 and rotate via Flip.
    fx.dwSize = sizeof(fx);
    fx.dwFillColor = 0x00010101;
    CHECK(IDirectDrawSurface7_Blt(primary, NULL, NULL, NULL, DDBLT_COLORFILL, &fx));
    fx.dwFillColor = 0x00020202;
    CHECK(IDirectDrawSurface7_Blt(back1, NULL, NULL, NULL, DDBLT_COLORFILL, &fx));
    fx.dwFillColor = 0x00030303;
    CHECK(IDirectDrawSurface7_Blt(back2, NULL, NULL, NULL, DDBLT_COLORFILL, &fx));
    CHECK(IDirectDrawSurface7_Flip(primary, NULL, DDFLIP_WAIT));
    lock.dwSize = sizeof(lock);
    CHECK(IDirectDrawSurface7_Lock(primary, NULL, &lock, 0, NULL));
    REQUIRE(((DWORD *)lock.lpSurface)[0] == 0x00020202);
    CHECK(IDirectDrawSurface7_Unlock(primary, NULL));
    CHECK(IDirectDrawSurface7_Flip(primary, NULL, DDFLIP_WAIT));
    CHECK(IDirectDrawSurface7_Lock(primary, NULL, &lock, 0, NULL));
    REQUIRE(((DWORD *)lock.lpSurface)[0] == 0x00030303);
    CHECK(IDirectDrawSurface7_Unlock(primary, NULL));

    // GetGDISurface + FlipToGDISurface + DuplicateSurface rejected for primary.
    CHECK(IDirectDraw7_GetGDISurface(dd7, &gdi));
    REQUIRE(gdi != NULL);
    IDirectDrawSurface7_Release(gdi);
    CHECK(IDirectDraw7_FlipToGDISurface(dd7));
    REQUIRE(IDirectDraw7_DuplicateSurface(dd7, primary, &dup) == DDERR_CANTDUPLICATE);

    // Offscreen surface + DuplicateSurface + Add/DeleteAttachedSurface.
    memset(&desc, 0, sizeof(desc));
    desc.dwSize = sizeof(desc);
    desc.dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT;
    desc.ddsCaps.dwCaps = DDSCAPS_OFFSCREENPLAIN | DDSCAPS_VIDEOMEMORY;
    desc.dwWidth = 8;
    desc.dwHeight = 8;
    CHECK(IDirectDraw7_CreateSurface(dd7, &desc, &off, NULL));
    fx.dwFillColor = 0x00aabbcc;
    CHECK(IDirectDrawSurface7_Blt(off, NULL, NULL, NULL, DDBLT_COLORFILL | DDBLT_ASYNC, &fx));
    CHECK(IDirectDraw7_DuplicateSurface(dd7, off, &dup));
    CHECK(IDirectDrawSurface7_Lock(dup, NULL, &lock, 0, NULL));
    REQUIRE(((DWORD *)lock.lpSurface)[0] == 0x00aabbcc);
    CHECK(IDirectDrawSurface7_Unlock(dup, NULL));

    CHECK(IDirectDraw7_CreateSurface(dd7, &desc, &extra, NULL));
    CHECK(IDirectDrawSurface7_AddAttachedSurface(off, extra));
    CHECK(IDirectDrawSurface7_DeleteAttachedSurface(off, 0, extra));

    // Blt with DDBLT_ROP (BLACKNESS/WHITENESS), KEYSRCOVERRIDE, MIRRORLEFTRIGHT, BltBatch.
    memset(&fx, 0, sizeof(fx));
    fx.dwSize = sizeof(fx);
    fx.dwROP = WHITENESS;
    CHECK(IDirectDrawSurface7_Blt(extra, NULL, NULL, NULL, DDBLT_ROP, &fx));
    CHECK(IDirectDrawSurface7_Lock(extra, NULL, &lock, 0, NULL));
    REQUIRE(((DWORD *)lock.lpSurface)[0] == 0xffffffff);
    CHECK(IDirectDrawSurface7_Unlock(extra, NULL));

    memset(&fx, 0, sizeof(fx));
    fx.dwSize = sizeof(fx);
    fx.dwDDFX = DDBLTFX_MIRRORLEFTRIGHT;
    fx.ddckSrcColorkey.dwColorSpaceLowValue = 0x00aabbcc;
    fx.ddckSrcColorkey.dwColorSpaceHighValue = 0x00aabbcc;
    CHECK(IDirectDrawSurface7_Blt(
        extra, NULL, off, NULL, DDBLT_DDFX | DDBLT_KEYSRCOVERRIDE, &fx));
    CHECK(IDirectDrawSurface7_Lock(extra, NULL, &lock, 0, NULL));
    // All source pixels matched source key -> destination stayed white.
    REQUIRE(((DWORD *)lock.lpSurface)[0] == 0xffffffff);
    CHECK(IDirectDrawSurface7_Unlock(extra, NULL));

    memset(&fx, 0, sizeof(fx));
    fx.dwSize = sizeof(fx);
    fx.dwROP = BLACKNESS;
    batch.dwFlags = DDBLT_ROP;
    batch.lpDDBltFx = &fx;
    CHECK(IDirectDrawSurface7_BltBatch(extra, &batch, 1, 0));
    CHECK(IDirectDrawSurface7_Lock(extra, NULL, &lock, 0, NULL));
    REQUIRE(((DWORD *)lock.lpSurface)[0] == 0);
    CHECK(IDirectDrawSurface7_Unlock(extra, NULL));

    // EnumSurfaces.
    CHECK(IDirectDraw7_EnumSurfaces(
        dd7, DDENUMSURFACES_ALL | DDENUMSURFACES_DOESEXIST, NULL, &surf_count, count_surfaces_cb));
    REQUIRE(surf_count >= 6);

    // Overlay surface vs non-overlay surface.
    REQUIRE(IDirectDrawSurface7_GetOverlayPosition(off, &ox, &oy) == DDERR_NOTAOVERLAYSURFACE);
    memset(&desc, 0, sizeof(desc));
    desc.dwSize = sizeof(desc);
    desc.dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT;
    desc.ddsCaps.dwCaps = DDSCAPS_OVERLAY | DDSCAPS_VIDEOMEMORY;
    desc.dwWidth = 4;
    desc.dwHeight = 4;
    CHECK(IDirectDraw7_CreateSurface(dd7, &desc, &overlay, NULL));
    fx.dwSize = sizeof(fx);
    fx.dwFillColor = 0x00445566;
    CHECK(IDirectDrawSurface7_Blt(overlay, NULL, NULL, NULL, DDBLT_COLORFILL, &fx));
    CHECK(IDirectDrawSurface7_SetOverlayPosition(overlay, 3, 5));
    CHECK(IDirectDrawSurface7_GetOverlayPosition(overlay, &ox, &oy));
    REQUIRE(ox == 3 && oy == 5);
    {
        RECT dst_rect = {4, 4, 8, 8};
        CHECK(IDirectDrawSurface7_UpdateOverlay(
            overlay, NULL, primary, &dst_rect, DDOVER_SHOW, NULL));
        CHECK(IDirectDrawSurface7_Lock(primary, NULL, &lock, 0, NULL));
        REQUIRE(*(DWORD *)((BYTE *)lock.lpSurface + 4 * lock.lPitch + 4 * 4) == 0x00445566);
        CHECK(IDirectDrawSurface7_Unlock(primary, NULL));
    }

    IDirectDrawSurface7_Release(overlay);
    IDirectDrawSurface7_Release(extra);
    IDirectDrawSurface7_Release(dup);
    IDirectDrawSurface7_Release(off);
    IDirectDrawSurface7_Release(back2);
    IDirectDrawSurface7_Release(back1);
    IDirectDrawSurface7_Release(primary);
    REQUIRE(IDirectDraw7_Release(dd7) == 0);
    puts("passed compatibility methods, multi-backbuffer, Blt/FX/ROP, EnumSurfaces & Overlays");
    return 0;
}

static int exercise_exports(HMODULE dll) {
    ThreadLockFn acquire = (ThreadLockFn)GetProcAddress(dll, MAKEINTRESOURCEA(1));
    SysmemFn sysmem = (SysmemFn)GetProcAddress(dll, MAKEINTRESOURCEA(2));
    ParseCmdFn parse_cmd = (ParseCmdFn)GetProcAddress(dll, MAKEINTRESOURCEA(3));
    InternalLockFn ilock = (InternalLockFn)GetProcAddress(dll, MAKEINTRESOURCEA(5));
    InternalUnlockFn iunlock = (InternalUnlockFn)GetProcAddress(dll, MAKEINTRESOURCEA(6));
    CreateFn create_ord = (CreateFn)GetProcAddress(dll, MAKEINTRESOURCEA(8));
    CreateClipperFn clipper_ord = (CreateClipperFn)GetProcAddress(dll, MAKEINTRESOURCEA(9));
    CreateExFn create_ex_ord = (CreateExFn)GetProcAddress(dll, MAKEINTRESOURCEA(10));
    ThreadLockFn release = (ThreadLockFn)GetProcAddress(dll, MAKEINTRESOURCEA(21));
    IsWindowedFn is_windowed = (IsWindowedFn)GetProcAddress(dll, "DDIsWindowed");
    EnableZoomFn enable_zoom = (EnableZoomFn)GetProcAddress(dll, "DDEnableZoom");
    DdGetProcAddressFn dd_get_proc = (DdGetProcAddressFn)GetProcAddress(dll, "DDGetProcAddress");
    DllGetClassObjectFn get_class = (DllGetClassObjectFn)GetProcAddress(dll, "DllGetClassObject");
    DllCanUnloadNowFn can_unload = (DllCanUnloadNowFn)GetProcAddress(dll, "DllCanUnloadNow");
    IClassFactory *factory = NULL;
    IDirectDraw7 *dd7 = NULL;
    IDirectDrawClipper *clipper = NULL;
    void *ret_cmd = (void *)0x1;

    REQUIRE(acquire && sysmem && parse_cmd && ilock && iunlock);
    REQUIRE(create_ord && clipper_ord && create_ex_ord && release);
    REQUIRE(is_windowed && enable_zoom && dd_get_proc && get_class && can_unload);
    REQUIRE(GetProcAddress(dll, MAKEINTRESOURCEA(11)) == GetProcAddress(dll, "DirectDrawEnumerateA"));
    REQUIRE(GetProcAddress(dll, MAKEINTRESOURCEA(12)) == GetProcAddress(dll, "DirectDrawEnumerateExA"));
    REQUIRE(GetProcAddress(dll, MAKEINTRESOURCEA(13)) == GetProcAddress(dll, "DirectDrawEnumerateExW"));
    REQUIRE(GetProcAddress(dll, MAKEINTRESOURCEA(14)) == GetProcAddress(dll, "DirectDrawEnumerateW"));
    REQUIRE(dd_get_proc(dll, "DirectDrawCreate") == (FARPROC)create_ord);

    REQUIRE(acquire() == 0);
    REQUIRE(acquire() == 0);
    REQUIRE(release() == 0);
    REQUIRE(release() == 0);
    REQUIRE(sysmem(0) == 0);
    REQUIRE(ilock(0, 0) == 0);
    REQUIRE(iunlock(0) == 0);
    REQUIRE(FAILED(parse_cmd(NULL, &ret_cmd)) && ret_cmd == NULL);
    REQUIRE(is_windowed() == TRUE);
    enable_zoom();
    REQUIRE(can_unload() == S_FALSE);

    // COM class factory for CLSID_DirectDraw7 + Initialize.
    CHECK(get_class(&CLSID_DirectDraw7, &IID_IClassFactory, (void **)&factory));
    CHECK(IClassFactory_CreateInstance(factory, NULL, &IID_IDirectDraw7, (void **)&dd7));
    CHECK(IDirectDraw7_Initialize(dd7, NULL));
    REQUIRE(IDirectDraw7_Initialize(dd7, NULL) == DDERR_ALREADYINITIALIZED);
    IDirectDraw7_Release(dd7);
    IClassFactory_Release(factory);

    // COM class factory for CLSID_DirectDrawClipper + Initialize.
    CHECK(get_class(&CLSID_DirectDrawClipper, &IID_IClassFactory, (void **)&factory));
    CHECK(IClassFactory_CreateInstance(factory, NULL, &IID_IDirectDrawClipper, (void **)&clipper));
    CHECK(IDirectDrawClipper_Initialize(clipper, NULL, 0));
    REQUIRE(IDirectDrawClipper_Initialize(clipper, NULL, 0) == DDERR_ALREADYINITIALIZED);
    IDirectDrawClipper_Release(clipper);
    IClassFactory_Release(factory);

    puts("passed DLL export ordinals, thread lock, helpers & COM class factory");
    return 0;
}

static int exercise_client_origin(IDirectDraw *draw) {
    HWND window = CreateWindowExW(0, L"STATIC", L"Yuri's Revenge client origin", WS_POPUP,
                                  320, 112, 640, 480, NULL, NULL, GetModuleHandleW(NULL), NULL);
    HWND menu;
    const RECT logical_client = {0, 0, 640, 480};
    const RECT logical_menu = {32, 48, 232, 148};
    const RECT physical_menu = {352, 160, 552, 260};
    const GetWindowRectFn initial_get_window_rect = GetWindowRect;
    const GetClientRectFn initial_get_client_rect = GetClientRect;
    const ScreenToClientFn initial_screen_to_client = ScreenToClient;
    const GetCursorPosFn initial_get_cursor_pos = GetCursorPos;
    const SetCursorPosFn initial_set_cursor_pos = SetCursorPos;
    const WindowFromPointFn initial_window_from_point = WindowFromPoint;
    const SetWindowPosFn initial_set_window_pos = SetWindowPos;
    const MoveWindowFn initial_move_window = MoveWindow;
    const SetWindowLongAFn initial_set_window_long_a = SetWindowLongA;
    const SetWindowLongWFn initial_set_window_long_w = SetWindowLongW;
    const GetSystemMetricsFn initial_get_system_metrics = GetSystemMetrics;
    const ShowWindowFn initial_show_window = ShowWindow;
    const EnumDisplaySettingsAFn initial_enum_display_settings_a = EnumDisplaySettingsA;
    const ChangeDisplaySettingsAFn initial_change_display_settings_a = ChangeDisplaySettingsA;
    const POINT zero = {0, 0};
    POINT physical = {0, 0};
    POINT point = {0, 0};
    POINT cursor = {0, 0};
    POINT saved_cursor = {0, 0};
    RECT menu_rect;
    RECT client_rect;
    LONG initial_style;
    LONG initial_ex_style;
    REQUIRE(window);
    initial_style = GetWindowLongW(window, GWL_STYLE);
    initial_ex_style = GetWindowLongW(window, GWL_EXSTYLE);
    menu = CreateWindowExW(0, L"STATIC", NULL, WS_CHILD, 32, 48, 200, 100, window, NULL,
                           GetModuleHandleW(NULL), NULL);
    REQUIRE(menu);
    REQUIRE(MapWindowPoints(window, NULL, &physical, 1) && physical.x == 320 && physical.y == 112);
    CHECK(IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_NORMAL));
    REQUIRE(ClientToScreen(window, &point) && point.x == physical.x && point.y == physical.y);

    // The game can copy from the composite to the primary before SetDisplayMode.
    CHECK(IDirectDraw_SetCooperativeLevel(draw, window,
                                         DDSCL_EXCLUSIVE | DDSCL_FULLSCREEN | DDSCL_NOWINDOWCHANGES));
    point.x = 17;
    point.y = 29;
    REQUIRE(ClientToScreen(window, &point) && point.x == 17 && point.y == 29);
    point = zero;
    REQUIRE(MapWindowPoints(window, NULL, &point, 1) && point.x == physical.x && point.y == physical.y);

    // Direct coordinate and cursor imports must work independently of USER32 hotpatching.
    REQUIRE(GetWindowRect != initial_get_window_rect);
    REQUIRE(GetClientRect != initial_get_client_rect);
    REQUIRE(ScreenToClient != initial_screen_to_client);
    REQUIRE(GetCursorPos != initial_get_cursor_pos);
    REQUIRE(SetCursorPos != initial_set_cursor_pos);
    REQUIRE(WindowFromPoint != initial_window_from_point);
    REQUIRE(SetWindowPos != initial_set_window_pos);
    REQUIRE(MoveWindow != initial_move_window);
    REQUIRE(SetWindowLongA != initial_set_window_long_a);
    REQUIRE(SetWindowLongW != initial_set_window_long_w);
    REQUIRE(GetSystemMetrics != initial_get_system_metrics);
    REQUIRE(ShowWindow != initial_show_window);
    REQUIRE(EnumDisplaySettingsA != initial_enum_display_settings_a);
    REQUIRE(ChangeDisplaySettingsA != initial_change_display_settings_a);
    CHECK(IDirectDraw_SetDisplayMode(draw, 640, 480, 16));
    REQUIRE(GetWindowRect(menu, &menu_rect) && EqualRect(&menu_rect, &logical_menu));
    REQUIRE(GetClientRect(window, &client_rect) && EqualRect(&client_rect, &logical_client));
    REQUIRE(GetSystemMetrics(SM_CXSCREEN) == 640 && GetSystemMetrics(SM_CYSCREEN) == 480);
    {
        DEVMODEA dm = {0};
        dm.dmSize = sizeof(dm);
        REQUIRE(EnumDisplaySettingsA(NULL, ENUM_CURRENT_SETTINGS, &dm));
        REQUIRE(dm.dmPelsWidth == 640 && dm.dmPelsHeight == 480 && dm.dmBitsPerPel == 16);
        REQUIRE(ChangeDisplaySettingsA(&dm, CDS_FULLSCREEN) == DISP_CHANGE_SUCCESSFUL);
    }

    // Bound window resize/restyle calls must be ignored while scaling is active.
    REQUIRE(SetWindowPos(window, HWND_TOP, 10, 20, 200, 150, SWP_NOACTIVATE));
    REQUIRE(MoveWindow(window, 30, 40, 200, 150, FALSE));
    REQUIRE(SetWindowLongA(window, GWL_STYLE, WS_OVERLAPPEDWINDOW) == initial_style);
    REQUIRE(SetWindowLongW(window, GWL_EXSTYLE, WS_EX_TOPMOST | WS_EX_WINDOWEDGE) == initial_ex_style);
    point = zero;
    REQUIRE(MapWindowPoints(window, NULL, &point, 1) && point.x == physical.x && point.y == physical.y);
    REQUIRE(GetWindowLongW(window, GWL_STYLE) == initial_style);
    REQUIRE(GetWindowLongW(window, GWL_EXSTYLE) == initial_ex_style);

    // ToolTipManager queries GetCursorPos followed by ScreenToClient; both must stay in logical space.
    point.x = 500;
    point.y = 300;
    REQUIRE(ScreenToClient(window, &point) && point.x == 500 && point.y == 300);
    point.x = 52;
    point.y = 78;
    REQUIRE(ScreenToClient(menu, &point) && point.x == 20 && point.y == 30);
    if (GetCursorPos(&cursor)) {
        REQUIRE(cursor.x >= 0 && cursor.x < 640 && cursor.y >= 0 && cursor.y < 480);
        saved_cursor = cursor;
        REQUIRE(ScreenToClient(window, &cursor)
                && cursor.x == saved_cursor.x && cursor.y == saved_cursor.y);
    } else {
        REQUIRE(GetLastError() == ERROR_ACCESS_DENIED);
    }
    REQUIRE(SetCursorPos(123, 234));
    point.x = 10;
    point.y = 10;
    REQUIRE(WindowFromPoint(point) == window);

    CHECK(IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_NORMAL));
    point = zero;
    REQUIRE(ClientToScreen(window, &point) && point.x == physical.x && point.y == physical.y);
    point.x = physical.x + 17;
    point.y = physical.y + 29;
    REQUIRE(ScreenToClient(window, &point) && point.x == 17 && point.y == 29);
    point.x = physical_menu.left + 20;
    point.y = physical_menu.top + 30;
    REQUIRE(ScreenToClient(menu, &point) && point.x == 20 && point.y == 30);
    REQUIRE(GetWindowRect(menu, &menu_rect) && EqualRect(&menu_rect, &physical_menu));
    REQUIRE(MoveWindow(window, physical.x + 12, physical.y + 8, 640, 480, FALSE));
    point = zero;
    REQUIRE(MapWindowPoints(window, NULL, &point, 1)
            && point.x == physical.x + 12 && point.y == physical.y + 8);
    REQUIRE(IDirectDraw_Release(draw) == 0);
    DestroyWindow(window);
    puts("Yuri's Revenge client origin smoke test passed");
    return 0;
}

static int exercise_yr_lifecycle(HMODULE dll) {
    CreateFn create = (CreateFn)GetProcAddress(dll, "DirectDrawCreate");
    IsWindowedFn is_windowed = (IsWindowedFn)GetProcAddress(dll, "DDIsWindowed");
    WNDCLASSW wc = {0};
    HWND window;
    MONITORINFO monitor = {0};
    IDirectDraw *dd = NULL;
    DEVMODEA dma = {0};
    DEVMODEW dmw = {0};
    WINDOWPLACEMENT wp = {0};
    RECT rc;
    HDC screen_dc;

    REQUIRE(create && is_windowed);
    wc.lpfnWndProc = yr_lifecycle_wndproc;
    wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = L"CncDdrawYrLifecycleTest";
    RegisterClassW(&wc);

    memset(&g_yr_state, 0, sizeof(g_yr_state));
    window = CreateWindowExW(0, wc.lpszClassName, L"Yuri's Revenge", WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                             200, 150, 800, 600, NULL, NULL, wc.hInstance, NULL);
    REQUIRE(window);
    monitor.cbSize = sizeof(monitor);
    REQUIRE(GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &monitor));
    g_yr_state.monitor_w = monitor.rcMonitor.right - monitor.rcMonitor.left;
    g_yr_state.monitor_h = monitor.rcMonitor.bottom - monitor.rcMonitor.top;
    // Reset any initial CreateWindow WM_SIZE before DirectDraw binds the window.
    g_yr_state.wm_size_count = 0;
    g_yr_state.saw_unexpected_monitor_size = FALSE;

    // Phase 1: Main menu at 800x600x16.
    CHECK(create(NULL, &dd, NULL));
    CHECK(IDirectDraw_SetCooperativeLevel(dd, window, DDSCL_EXCLUSIVE | DDSCL_FULLSCREEN));
    REQUIRE(is_windowed() == FALSE);
    REQUIRE(!g_yr_state.saw_unexpected_monitor_size);
    CHECK(IDirectDraw_SetDisplayMode(dd, 800, 600, 16));
    REQUIRE(!g_yr_state.saw_unexpected_monitor_size);
    REQUIRE(g_yr_state.last_size_w == 800 && g_yr_state.last_size_h == 600);
    REQUIRE(g_yr_state.last_disp_bpp == 16 && g_yr_state.last_disp_w == 800 && g_yr_state.last_disp_h == 600);
    REQUIRE(GetSystemMetrics(SM_CXSCREEN) == 800 && GetSystemMetrics(SM_CYSCREEN) == 600);
    REQUIRE(GetClientRect(window, &rc) && rc.right == 800 && rc.bottom == 600);
    dma.dmSize = sizeof(dma);
    REQUIRE(EnumDisplaySettingsA(NULL, ENUM_CURRENT_SETTINGS, &dma));
    REQUIRE(dma.dmPelsWidth == 800 && dma.dmPelsHeight == 600 && dma.dmBitsPerPel == 16);
    dmw.dmSize = sizeof(dmw);
    REQUIRE(EnumDisplaySettingsW(NULL, ENUM_CURRENT_SETTINGS, &dmw));
    REQUIRE(dmw.dmPelsWidth == 800 && dmw.dmPelsHeight == 600 && dmw.dmBitsPerPel == 16);
    wp.length = sizeof(wp);
    REQUIRE(GetWindowPlacement(window, &wp));
    REQUIRE(wp.rcNormalPosition.left == 0 && wp.rcNormalPosition.top == 0
            && wp.rcNormalPosition.right == 800 && wp.rcNormalPosition.bottom == 600);
    // Game attempts to maximize, restore, reposition, or re-style the host window must be blocked.
    ShowWindow(window, SW_SHOWMAXIMIZED);
    ShowWindow(window, SW_SHOWNORMAL);
    REQUIRE(SetWindowPlacement(window, &wp));
    REQUIRE(SetWindowPos(window, HWND_TOP, 0, 0, 640, 480, SWP_NOACTIVATE));
    REQUIRE(MoveWindow(window, 10, 10, 640, 480, FALSE));
    SetWindowLongA(window, GWL_STYLE, WS_OVERLAPPEDWINDOW | WS_VISIBLE);
    REQUIRE((GetWindowLongW(window, GWL_STYLE) & WS_OVERLAPPEDWINDOW) == 0);
    REQUIRE(!g_yr_state.saw_unexpected_monitor_size);

    // Phase 2: Enter skirmish at 1280x720x16 (distinct from 800x600 and 1080p/2K monitors).
    CHECK(IDirectDraw_RestoreDisplayMode(dd));
    REQUIRE(IDirectDraw_Release(dd) == 0);
    dd = NULL;
    REQUIRE(!g_yr_state.saw_unexpected_monitor_size);

    CHECK(create(NULL, &dd, NULL));
    CHECK(IDirectDraw_SetCooperativeLevel(dd, window, DDSCL_EXCLUSIVE | DDSCL_FULLSCREEN));
    REQUIRE(is_windowed() == FALSE);
    REQUIRE(!g_yr_state.saw_unexpected_monitor_size);
    CHECK(IDirectDraw_SetDisplayMode(dd, 1280, 720, 16));
    REQUIRE(!g_yr_state.saw_unexpected_monitor_size);
    REQUIRE(g_yr_state.last_size_w == 1280 && g_yr_state.last_size_h == 720);
    REQUIRE(GetSystemMetrics(SM_CXSCREEN) == 1280 && GetSystemMetrics(SM_CYSCREEN) == 720);
    REQUIRE(GetClientRect(window, &rc) && rc.right == 1280 && rc.bottom == 720);
    REQUIRE(EnumDisplaySettingsA(NULL, ENUM_CURRENT_SETTINGS, &dma));
    REQUIRE(dma.dmPelsWidth == 1280 && dma.dmPelsHeight == 720 && dma.dmBitsPerPel == 16);
    screen_dc = GetDC(NULL);
    REQUIRE(screen_dc != NULL);
    REQUIRE(GetDeviceCaps(screen_dc, HORZRES) == 1280
            && GetDeviceCaps(screen_dc, VERTRES) == 720
            && GetDeviceCaps(screen_dc, BITSPIXEL) == 16);
    ReleaseDC(NULL, screen_dc);

    // Phase 3: End skirmish -> return to 800x600x16 menu while remaining fullscreen.
    CHECK(IDirectDraw_RestoreDisplayMode(dd));
    REQUIRE(IDirectDraw_Release(dd) == 0);
    dd = NULL;

    CHECK(create(NULL, &dd, NULL));
    CHECK(IDirectDraw_SetCooperativeLevel(dd, window, DDSCL_EXCLUSIVE | DDSCL_FULLSCREEN));
    REQUIRE(is_windowed() == FALSE);
    CHECK(IDirectDraw_SetDisplayMode(dd, 800, 600, 16));
    REQUIRE(is_windowed() == FALSE);
    REQUIRE(!g_yr_state.saw_unexpected_monitor_size);
    REQUIRE(g_yr_state.last_size_w == 800 && g_yr_state.last_size_h == 600);
    REQUIRE(GetSystemMetrics(SM_CXSCREEN) == 800 && GetSystemMetrics(SM_CYSCREEN) == 600);
    REQUIRE(EnumDisplaySettingsA(NULL, ENUM_CURRENT_SETTINGS, &dma));
    REQUIRE(dma.dmPelsWidth == 800 && dma.dmPelsHeight == 600 && dma.dmBitsPerPel == 16);

    CHECK(IDirectDraw_RestoreDisplayMode(dd));
    REQUIRE(IDirectDraw_Release(dd) == 0);
    DestroyWindow(window);
    puts("Yuri's Revenge lifecycle smoke test passed");
    return 0;
}

int main(int argc, char **argv) {
    wchar_t path[MAX_PATH];
    const DWORD len = GetModuleFileNameW(NULL, path, MAX_PATH);
    wchar_t *base;
    HMODULE dll;
    CreateFn create;
    IDirectDraw *draw = NULL, *secondary = NULL;
    HWND window = NULL;
    GetClientRectFn cached_client_rect = NULL;
    RECT physical_client, client;
    REQUIRE(sizeof(void *) == 4 && len && len < MAX_PATH);
    base = wcsrchr(path, L'\\');
    REQUIRE(base && (size_t)(base - path) + 11 < MAX_PATH);
    wcscpy(base + 1, L"ddraw.dll");
    dll = LoadLibraryW(path);
    if (!dll) fprintf(stderr, "LoadLibraryW failed with Win32 error %lu\n", GetLastError());
    REQUIRE(dll);
    create = (CreateFn)GetProcAddress(dll, "DirectDrawCreate");
    REQUIRE(create);
    CHECK(create(NULL, &draw, NULL));
    if (argc == 2 && strcmp(argv[1], "--client-origin") == 0) {
        int result = exercise_client_origin(draw);
        if (result == 0) {
            result = exercise_yr_lifecycle(dll);
        }
        FreeLibrary(dll);
        return result;
    }
    if (argc == 2 && strcmp(argv[1], "--present") == 0) {
        window = CreateWindowExW(0, L"STATIC", L"cnc-ddraw wgpu test", WS_OVERLAPPEDWINDOW,
                                 CW_USEDEFAULT, CW_USEDEFAULT, 640, 480, NULL, NULL,
                                 GetModuleHandleW(NULL), NULL);
        REQUIRE(window);
        ShowWindow(window, SW_SHOW);
        UpdateWindow(window);
        cached_client_rect = (GetClientRectFn)GetProcAddress(GetModuleHandleW(L"user32.dll"), "GetClientRect");
        REQUIRE(cached_client_rect && cached_client_rect(window, &physical_client));
        // Prince of Qin binds a second DirectDraw object that never creates a primary surface.
        CHECK(create(NULL, &secondary, NULL));
        CHECK(IDirectDraw_SetCooperativeLevel(secondary, window, DDSCL_NORMAL));
        CHECK(IDirectDraw_SetDisplayMode(secondary, 321, 201, 16));
        CHECK(IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_NORMAL));
        REQUIRE(count_present_windows(window) == 0);
    } else {
        REQUIRE(argc == 1);
    }
    REQUIRE(exercise(draw, 8) == 0);
    if (window) {
        LONG old_style = GetWindowLongW(window, GWL_STYLE);
        RECT old_rect, fullscreen, restored;
        RECT logical_client = {0, 0, 321, 201};
        MONITORINFO monitor = {0};
        REQUIRE(count_present_windows(window) == 1);
        REQUIRE(IDirectDraw_Release(secondary) == 0);
        monitor.cbSize = sizeof(monitor);
        REQUIRE(GetWindowRect(window, &old_rect));
        REQUIRE(GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &monitor));
        CHECK(IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_FULLSCREEN | DDSCL_EXCLUSIVE));
        REQUIRE(GetWindowRect(window, &fullscreen));
        REQUIRE(EqualRect(&monitor.rcMonitor, &fullscreen));
        REQUIRE(exercise(draw, 16) == 0);
        REQUIRE(cached_client_rect(window, &client) && EqualRect(&client, &logical_client));

        // Alt+Enter presentation mode must persist across RestoreDisplayMode and Draw recreation.
        {
            IsWindowedFn is_windowed = (IsWindowedFn)GetProcAddress(dll, "DDIsWindowed");
            IDirectDraw *recreated = NULL;
            RECT after_recreate;
            REQUIRE(is_windowed && is_windowed() == FALSE);
            SendMessageW(window, WM_SYSKEYDOWN, VK_RETURN, (LPARAM)(1 << 29));
            REQUIRE(is_windowed() == TRUE);
            CHECK(IDirectDraw_RestoreDisplayMode(draw));
            REQUIRE(IDirectDraw_Release(draw) == 0);
            draw = NULL;
            CHECK(create(NULL, &recreated, NULL));
            CHECK(IDirectDraw_SetCooperativeLevel(recreated, window, DDSCL_FULLSCREEN | DDSCL_EXCLUSIVE));
            CHECK(IDirectDraw_SetDisplayMode(recreated, 800, 600, 16));
            REQUIRE(is_windowed() == TRUE);
            SendMessageW(window, WM_SYSKEYDOWN, VK_RETURN, (LPARAM)(1 << 29));
            REQUIRE(is_windowed() == FALSE);
            CHECK(IDirectDraw_RestoreDisplayMode(recreated));
            REQUIRE(IDirectDraw_Release(recreated) == 0);
            CHECK(create(NULL, &draw, NULL));
            CHECK(IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_FULLSCREEN | DDSCL_EXCLUSIVE));
            REQUIRE(is_windowed() == FALSE);
            REQUIRE(GetWindowRect(window, &after_recreate));
            REQUIRE(EqualRect(&monitor.rcMonitor, &after_recreate));
            CHECK(IDirectDraw_SetDisplayMode(draw, 800, 600, 16));
            REQUIRE(is_windowed() == FALSE);
        }

        CHECK(IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_NORMAL));
        REQUIRE(GetWindowLongW(window, GWL_STYLE) == old_style);
        REQUIRE(GetWindowRect(window, &restored) && EqualRect(&old_rect, &restored));
        REQUIRE(cached_client_rect(window, &client) && EqualRect(&client, &physical_client));
    } else {
        REQUIRE(exercise(draw, 16) == 0);
    }
    REQUIRE(exercise(draw, 32) == 0);
    CHECK(IDirectDraw_RestoreDisplayMode(draw));
    REQUIRE(IDirectDraw_Release(draw) == 0);
    REQUIRE(exercise_interfaces(dll, window) == 0);
    REQUIRE(exercise_compat(dll) == 0);
    REQUIRE(exercise_exports(dll) == 0);
    if (window) DestroyWindow(window);
    FreeLibrary(dll);
    puts("x86 DirectDraw smoke test passed");
    return 0;
}
