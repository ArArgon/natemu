// dx-test: Direct3D 11 through DXVK's native Linux build, without a window. Each step reads its pixels (or buffer) back and
// compares every one with values computed here: "DX-PASS name" or "DX-FAIL name why"; last line DX-DONE.
#include <windows.h>
#include <d3d11_4.h>
#include <dxgi1_6.h>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <string>
#include <vector>
#include "shaders.h"

static int fails;
struct Err { std::string s; };
#define HR(x) do { HRESULT h_ = (x); if (FAILED(h_)) { char b_[300]; snprintf(b_, sizeof b_, "%s = 0x%08x", #x, (unsigned)h_); throw Err{b_}; } } while (0)
static void step(const char *n, const std::function<std::string()> &f) {
    std::string e; try { e = f(); } catch (Err &x) { e = x.s; }
    printf(e.empty() ? "DX-PASS %s\n" : "DX-FAIL %s %s\n", n, e.c_str()); fflush(stdout); fails += !e.empty();
}
constexpr int N = 256;
constexpr uint32_t BG = 0xff000000;                                                      // 0xAABBGGRR
static uint32_t sum(const void *p, size_t n) { uint32_t h = 2166136261u; for (size_t i = 0; i < n; i++) h = (h ^ ((const uint8_t *)p)[i]) * 16777619u; return h; }
struct Vtx { float p[3], c[4]; };
// Compares an image with one triangle over BG. Pixel centres within 1/16 pixel of an edge are not judged; colours may be off by 1.
static std::string triangle(const std::vector<uint32_t> &im, const Vtx *v) {
    double px[3], py[3]; for (int i = 0; i < 3; i++) px[i] = (v[i].p[0] + 1) * N / 2, py[i] = (1 - v[i].p[1]) * N / 2;
    double area = (px[1] - px[0]) * (py[2] - py[0]) - (py[1] - py[0]) * (px[2] - px[0]); int in = 0, bad = 0; char first[160] = "";
    for (int y = 0; y < N; y++) for (int x = 0; x < N; x++) {
        double w[3]; bool skip = false, inside = true;
        for (int i = 0; i < 3; i++) {
            int p = (i + 1) % 3, q = (i + 2) % 3; double e = (px[q] - px[p]) * (y + .5 - py[p]) - (py[q] - py[p]) * (x + .5 - px[p]);
            skip |= std::fabs(e) / std::hypot(px[q] - px[p], py[q] - py[p]) < 1. / 16; w[i] = e / area; inside &= w[i] > 0;
        }
        if (skip) continue;
        uint32_t got = im[y * N + x]; bool wrong = false; in += inside;
        for (int k = 0; k < 4; k++) {
            int g = got >> k * 8 & 255, t = inside ? (int)std::lround(255 * (w[0] * v[0].c[k] + w[1] * v[1].c[k] + w[2] * v[2].c[k])) : (int)(BG >> k * 8 & 255);
            wrong |= std::abs(g - t) > inside;
        }
        if (wrong && !bad++) snprintf(first, sizeof first, " wrong pixels, first at %d,%d: %08x (%s)", x, y, got, inside ? "inside" : "outside");
    }
    printf("  image checksum %08x, %d pixels inside, %d wrong\n", sum(im.data(), im.size() * 4), in, bad);
    return bad ? std::to_string(bad) + first : "";
}

int main() {
    ID3D11Device *d = nullptr; ID3D11DeviceContext *c = nullptr; ID3D11Texture2D *rt, *back; ID3D11RenderTargetView *rtv = nullptr;
    step("device", [&]() -> std::string {
        IDXGIFactory1 *f; HR(CreateDXGIFactory1(__uuidof(IDXGIFactory1), (void **)&f));
        IDXGIAdapter1 *a; HR(f->EnumAdapters1(0, &a)); DXGI_ADAPTER_DESC1 ad; HR(a->GetDesc1(&ad));
        char name[128]; for (int i = 0; i < 128; i++) name[i] = (char)ad.Description[i];
        printf("DX-ADAPTER \"%s\" vendor=%04x device=%04x\n", name, ad.VendorId, ad.DeviceId);
        D3D_FEATURE_LEVEL want[] = {D3D_FEATURE_LEVEL_12_1, D3D_FEATURE_LEVEL_12_0, D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_9_3}, got;
        HR(D3D11CreateDevice(a, D3D_DRIVER_TYPE_UNKNOWN, nullptr, 0, want, 7, D3D11_SDK_VERSION, &d, &got, &c));
        printf("DX-LEVEL %d_%d\n", got >> 12, got >> 8 & 15);
        D3D11_TEXTURE2D_DESC t = {N, N, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM, {1, 0}, D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET, 0, 0};
        HR(d->CreateTexture2D(&t, nullptr, &rt)); HR(d->CreateRenderTargetView(rt, nullptr, &rtv));
        t.Usage = D3D11_USAGE_STAGING; t.BindFlags = 0; t.CPUAccessFlags = D3D11_CPU_ACCESS_READ; HR(d->CreateTexture2D(&t, nullptr, &back));
        D3D11_VIEWPORT v = {0, 0, N, N, 0, 1}; c->RSSetViewports(1, &v); return "";
    });
    if (!rtv) { printf("DX-DONE %d failed\n", fails); fflush(stdout); _Exit(1); }
    auto buffer = [&](const void *p, UINT n, UINT bind, UINT misc = 0, UINT stride = 0, D3D11_USAGE u = D3D11_USAGE_DEFAULT, UINT cpu = 0) {
        D3D11_BUFFER_DESC b = {n, u, bind, cpu, misc, stride}; D3D11_SUBRESOURCE_DATA s = {p, 0, 0}; ID3D11Buffer *r; HR(d->CreateBuffer(&b, p ? &s : nullptr, &r)); return r;
    };
    auto draw = [&](const Vtx *v) {                                                      // one triangle on a cleared target, read back
        const float black[4] = {0, 0, 0, 1}; c->OMSetRenderTargets(1, &rtv, nullptr); c->ClearRenderTargetView(rtv, black);
        ID3D11Buffer *b = buffer(v, 3 * sizeof(Vtx), D3D11_BIND_VERTEX_BUFFER); UINT st = sizeof(Vtx), of = 0; c->IASetVertexBuffers(0, 1, &b, &st, &of); c->Draw(3, 0);
        c->CopyResource(back, rt); D3D11_MAPPED_SUBRESOURCE m; HR(c->Map(back, 0, D3D11_MAP_READ, 0, &m));
        std::vector<uint32_t> r(N * N); for (int y = 0; y < N; y++) memcpy(&r[y * N], (char *)m.pData + y * m.RowPitch, N * 4);
        c->Unmap(back, 0); return r;
    };
    Vtx tri[3] = {{{-.75f, -.75f, .5f}, {1, 0, 0, 1}}, {{0, .75f, .5f}, {0, 1, 0, 1}}, {{.75f, -.75f, .5f}, {0, 0, 1, 1}}};
    step("triangle", [&]() -> std::string {
        ID3D11VertexShader *vs; ID3D11PixelShader *ps; ID3D11InputLayout *il;
        HR(d->CreateVertexShader(vs_dxbc, sizeof vs_dxbc, nullptr, &vs)); HR(d->CreatePixelShader(ps_dxbc, sizeof ps_dxbc, nullptr, &ps));
        D3D11_INPUT_ELEMENT_DESC e[] = {{"POSITION", 0, DXGI_FORMAT_R32G32B32_FLOAT, 0, 0, D3D11_INPUT_PER_VERTEX_DATA, 0}, {"COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 12, D3D11_INPUT_PER_VERTEX_DATA, 0}};
        HR(d->CreateInputLayout(e, 2, vs_dxbc, sizeof vs_dxbc, &il));
        const float cb[8] = {1, 1, 1, 1, 1, 1, 1, 1}; ID3D11Buffer *b = buffer(cb, sizeof cb, D3D11_BIND_CONSTANT_BUFFER);
        c->VSSetConstantBuffers(0, 1, &b); c->PSSetConstantBuffers(0, 1, &b); c->IASetInputLayout(il); c->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        c->VSSetShader(vs, nullptr, 0); c->PSSetShader(ps, nullptr, 0); return triangle(draw(tri), tri);
    });
    step("depth-clip", [&]() -> std::string {                                            // beyond the far plane: gone with clipping on, there with it off
        for (auto &v : tri) v.p[2] = 1.5f;
        for (uint32_t p : draw(tri)) if (p != BG) return "drawn although clipping is on";
        D3D11_RASTERIZER_DESC r = {D3D11_FILL_SOLID, D3D11_CULL_BACK, FALSE, 0, 0, 0, FALSE, FALSE, FALSE, FALSE}; ID3D11RasterizerState *s; HR(d->CreateRasterizerState(&r, &s));
        c->RSSetState(s); return triangle(draw(tri), tri);
    });
    step("compute", [&]() -> std::string {
        constexpr UINT M = 65536; std::vector<uint32_t> in(M); for (UINT i = 0; i < M; i++) in[i] = i * i + 7;
        ID3D11ComputeShader *cs; HR(d->CreateComputeShader(cs_dxbc, sizeof cs_dxbc, nullptr, &cs));
        ID3D11Buffer *a = buffer(in.data(), M * 4, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, 4), *b = buffer(nullptr, M * 4, D3D11_BIND_UNORDERED_ACCESS, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, 4),
                     *r = buffer(nullptr, M * 4, 0, 0, 0, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ);
        ID3D11ShaderResourceView *srv; HR(d->CreateShaderResourceView(a, nullptr, &srv)); ID3D11UnorderedAccessView *uav; HR(d->CreateUnorderedAccessView(b, nullptr, &uav));
        c->CSSetShader(cs, nullptr, 0); c->CSSetShaderResources(0, 1, &srv); c->CSSetUnorderedAccessViews(0, 1, &uav, nullptr); c->Dispatch(M / 64, 1, 1);
        c->CopyResource(r, b); D3D11_MAPPED_SUBRESOURCE m; HR(c->Map(r, 0, D3D11_MAP_READ, 0, &m));
        int bad = 0; for (UINT i = 0; i < M; i++) bad += ((uint32_t *)m.pData)[i] != in[i] * 2654435761u + (i ^ 2016);
        printf("  buffer checksum %08x, %d wrong of %u\n", sum(m.pData, M * 4), bad, M); return bad ? std::to_string(bad) + " wrong values" : "";
    });
    printf("DX-DONE %d failed\n", fails); fflush(stdout); _Exit(fails != 0);
}
