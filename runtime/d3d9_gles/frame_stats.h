#pragma once
// [FO2 FRAMES] (FO2_FRAME_STATS=1): the time between frames reaching the screen, frame by frame, in races only
// (fo2InRace: the physics stepped in the last 300 ms, not paused). The [NFSU2 PERF] line averages 120 frames, which
// hides what a player sees as stutter; this report gives the distribution, the measure of the R36S targets
// (p50 30 FPS, p90 28, p99 25):
//   every 600 race frames: that window, then the race so far: FPS at p50 / p90 / p99 (the frame time 50 / 90 / 99 %
//     of frames are at or under), the worst frame, the share of frames slower than 30 / 28 / 25 FPS, physics steps per
//     frame (100 Hz fixed: slow frames run more), CPU clock and its current limit (lowered when the chip throttles),
//     GPU clock and load, temperature;
//   when a race ends (or is paused): the whole race, then every race since launch.
// The first 60 frames of each race (or after a pause) are left out: they hold the loading screen's last frame.
// FO2_FRAME_STATS=2 also writes frames.csv beside the binary: one line per frame shown (index, ms, physics steps,
// in race). Times are taken once a frame is handed to the display (after the swap): on the presenter thread, or
// the render thread without it. Histogram of 0.1 ms bins (to the nearest) up to 200 ms.
#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dirent.h>
#include <mutex>
#include <string>

bool fo2InRace();                                    // guest_runtime.cpp
extern "C" uint64_t fo2PhysicsStepsTotal();          // guest_runtime.cpp

namespace fo2_frames {

constexpr int kBins = 2000;   // 0.1 ms each; the last one holds every frame of 200 ms or more

struct Hist {
    uint32_t bin[kBins + 1];
    uint64_t n, steps;
    double sum, max;
    void reset() { std::memset(this, 0, sizeof *this); }
    void add(double ms, uint64_t st) {
        int b = static_cast<int>(ms * 10.0 + 0.5);   // nearest 0.1 ms
        if (b < 0) b = 0;
        if (b > kBins) b = kBins;
        ++bin[b]; ++n; steps += st; sum += ms;
        if (ms > max) max = ms;
    }
    void merge(const Hist& o) {
        for (int b = 0; b <= kBins; ++b) bin[b] += o.bin[b];
        n += o.n; steps += o.steps; sum += o.sum;
        if (o.max > max) max = o.max;
    }
    double pct(double p) const {   // frame time (ms) at or under which p % of the frames are
        if (!n) return 0;
        uint64_t want = static_cast<uint64_t>(std::ceil(p / 100.0 * static_cast<double>(n)));
        if (!want) want = 1;
        uint64_t acc = 0;
        for (int b = 0; b <= kBins; ++b) {
            acc += bin[b];
            if (acc >= want) return b == kBins ? max : b / 10.0;
        }
        return max;
    }
    double slower(double ms) const {   // % of frames longer than ms
        if (!n) return 0;
        uint64_t c = 0;
        for (int b = static_cast<int>(ms * 10.0) + 1; b <= kBins; ++b) c += bin[b];   // bins above ms
        return 100.0 * static_cast<double>(c) / static_cast<double>(n);
    }
};

inline long readLong(const std::string& p) {
    long v = -1;
    if (p.empty()) return v;
    if (FILE* f = std::fopen(p.c_str(), "r")) { if (std::fscanf(f, "%ld", &v) != 1) v = -1; std::fclose(f); }
    return v;
}

struct State {
    std::mutex m;
    int level = -1;
    FILE* csv = nullptr;
    uint64_t lastNs = 0, lastSteps = 0, frameIndex = 0;
    bool inRace = false;
    unsigned race = 0, skip = 0;
    Hist window, cur, all;
    std::string gpuFreq, gpuLoad;
    bool probed = false;
};
inline State& state() { static State s; return s; }

inline void probe(State& s) {
    s.probed = true;
    if (DIR* d = opendir("/sys/class/devfreq")) {
        while (dirent* e = readdir(d)) {
            const std::string name = e->d_name;
            if (name.find("gpu") == std::string::npos) continue;
            s.gpuFreq = "/sys/class/devfreq/" + name + "/cur_freq";
            s.gpuLoad = "/sys/class/devfreq/" + name + "/load";
            break;
        }
        closedir(d);
    }
}

inline void print(const char* what, const Hist& h, bool machine) {
    if (!h.n) return;
    const auto fps = [](double ms) { return ms > 0 ? 1000.0 / ms : 0.0; };
    const double p50 = h.pct(50), p90 = h.pct(90), p99 = h.pct(99);
    char extra[192] = "";
    if (machine) {
        State& s = state();
        const long cur = readLong("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq");
        const long lim = readLong("/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq");
        const long temp = readLong("/sys/class/thermal/thermal_zone0/temp");
        const long gpu = readLong(s.gpuFreq);
        long load = -1;
        if (!s.gpuLoad.empty()) if (FILE* f = std::fopen(s.gpuLoad.c_str(), "r")) { if (std::fscanf(f, "%ld", &load) != 1) load = -1; std::fclose(f); }
        std::snprintf(extra, sizeof extra, "; CPU %ld MHz (limit %ld), GPU %ld MHz, load %ld%%, %.1f C",
                      cur / 1000, lim / 1000, gpu > 0 ? gpu / 1000000 : -1, load, temp / 1000.0);
    }
    std::printf("[FO2 FRAMES] %s: %llu frames (%.1f s): FPS p50 %.1f, p90 %.1f, p99 %.1f, worst %.1f;"
                " ms p50 %.1f, p90 %.1f, p99 %.1f, max %.1f; slower than 30/28/25 FPS: %.1f/%.1f/%.1f %%;"
                " physics %.2f steps/frame%s\n",
                what, static_cast<unsigned long long>(h.n), h.sum / 1000.0, fps(p50), fps(p90), fps(p99), fps(h.max),
                p50, p90, p99, h.max, h.slower(1000.0 / 30), h.slower(1000.0 / 28), h.slower(1000.0 / 25),
                static_cast<double>(h.steps) / static_cast<double>(h.n), extra);
}

// Once per frame handed to the display, with the time it was.
inline void onShown(uint64_t nowNs) {
    State& s = state();
    if (s.level < 0) {
        const char* e = std::getenv("FO2_FRAME_STATS");
        s.level = e ? std::atoi(e) : 0;
        if (s.level > 0) {
            if (s.level >= 2) {
                s.csv = std::fopen("frames.csv", "w");
                if (s.csv) { std::setvbuf(s.csv, nullptr, _IOFBF, 1 << 16); std::fputs("frame,ms,physics_steps,race\n", s.csv); }
            }
            std::printf("[FO2 FRAMES] frame statistics on (FO2_FRAME_STATS=%d)%s\n", s.level, s.csv ? ", frames.csv written" : "");
        }
    }
    if (s.level <= 0) return;
    std::lock_guard<std::mutex> l(s.m);
    if (!s.probed) probe(s);
    const uint64_t steps = fo2PhysicsStepsTotal();
    if (!s.lastNs) { s.lastNs = nowNs; s.lastSteps = steps; return; }
    const double ms = static_cast<double>(nowNs - s.lastNs) / 1e6;
    const uint64_t st = steps - s.lastSteps;
    s.lastNs = nowNs; s.lastSteps = steps;
    ++s.frameIndex;
    const bool race = fo2InRace();
    if (s.csv) std::fprintf(s.csv, "%llu,%.3f,%llu,%d\n", static_cast<unsigned long long>(s.frameIndex), ms,
                            static_cast<unsigned long long>(st), race ? 1 : 0);
    char what[64];
    if (race) {
        if (!s.inRace) {
            s.inRace = true; s.skip = 60; ++s.race;
            s.window.reset(); s.cur.reset();
            std::printf("[FO2 FRAMES] race %u started\n", s.race);
        }
        if (s.skip) { --s.skip; return; }
        s.window.add(ms, st);
        s.cur.add(ms, st);
        if (s.window.n >= 600) {
            std::snprintf(what, sizeof what, "race %u, last 600", s.race);
            print(what, s.window, true);
            std::snprintf(what, sizeof what, "race %u so far", s.race);
            print(what, s.cur, false);
            s.window.reset();
            if (s.csv) std::fflush(s.csv);
        }
    } else if (s.inRace) {
        s.inRace = false;
        if (s.cur.n) {
            std::snprintf(what, sizeof what, "race %u ended (or paused)", s.race);
            print(what, s.cur, true);
            s.all.merge(s.cur);
            print("all races since launch", s.all, false);
        }
        if (s.csv) std::fflush(s.csv);
    }
}

}  // namespace fo2_frames
