#include <set>
#include <condition_variable>
#include "guest_runtime.h"
#include "android_resolution.h"
#include "guest_memory.h"
#include "guest_heap.h"
#include "runtime_log.h"
#include "frame_pacer.h"
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
#include "d3d9_bridge.h"
#include "nfs_widescreen.h"
#include "nfs_exe_addr.h"
#include "fo2_exe_profile.h"   // the lifted exe: page hashes and import slots (scripts/make_exe_profile.py)
#include "fo2_text_tables.h"   // and the switch tables its code reads in .text (scripts/make_text_tables.py)   // v10 addresses -> the lifted exe's (config/exe_functions.txt)
#endif
#include <array>
#include <cmath>
#include <tuple>
#include <utility>
#include <string_view>
#include <unordered_map>
#include <vector>
#include <map>
#include <memory>
#include <mutex>
#include <fstream>
#include <iterator>
#include <sstream>
#include <iomanip>
#include <algorithm>
#include <cctype>
#include <chrono>
#include <ctime>
#include <thread>
#include <atomic>
#include <unistd.h>
#include <pthread.h>
#include <filesystem>
#include <fcntl.h>
#include <sys/stat.h>
#include <cerrno>
#include <deque>
#ifdef __ANDROID__
#include <aaudio/AAudio.h>
#elif defined(NFS_SDL_AUDIO)
#include <SDL2/SDL.h>
#endif
#include <arpa/inet.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
// GDI text (win32_extra_imports.inc): glyphs rasterized from a TrueType font at the requested size.
#define STB_TRUETYPE_IMPLEMENTATION
#define STBTT_STATIC
#include "../../third_party/stb/stb_truetype.h"

extern "C" {
#include "recomp_types.h"
#include "pe_format.h"
#include "nfs_runtime.h"

// Guest CPU state: per host thread when RECOMP_TLS is __thread (R36S parallel guest threads, see
// HANDOVER 6.18), otherwise one global CPU swapped by State::save/load at machine handovers.
#ifdef RECOMP_TLS_STRUCT
// One struct (recomp_types.h, RECOMP_TLS_STRUCT): registers, flags, x87 window (fp_sp starts in the middle
// of the 256 slots), FPU control word, segments, MMX. Positional: eax..ebp, flags, cur_func, fs/gs base,
// icall_va, fp_top, fp_sp, fpu_cw.
static_assert(sizeof(((RecompCpu*)0)->st_win)/sizeof(double)==RECOMP_X87_SLOTS,"x87 window size");
RECOMP_TLS RecompCpu g_cpu={0,0,0,0,0,0,0,0, 0,0,0,0, 0,0,0,0, 0,RECOMP_X87_SLOTS/2, 0x027f};
#define nfs_icall_va (g_cpu.icall_va)
#else
RECOMP_TLS uint32_t g_eax, g_ecx, g_edx, g_esp, g_ebx, g_esi, g_edi, g_ebp;
#ifndef RECOMP_X87_WINDOW
double g_st[8];
#endif
RECOMP_TLS int g_fp_top;
RECOMP_TLS uint16_t g_fpu_cw = 0x027f;
RECOMP_TLS uint16_t g_seg_cs, g_seg_ds, g_seg_es, g_seg_fs, g_seg_gs, g_seg_ss;
RECOMP_TLS uint64_t g_mm[8];
RECOMP_TLS uint32_t g_fs_base, g_gs_base, g_cur_func;
RECOMP_TLS uint32_t nfs_icall_va;  // VA of the indirect call in flight (arm64_guest.h)
#endif
RECOMP_TLS uint32_t g_grp_entry;  // entry a merged group's wrapper asks its body for (arm64_guest.h)
RECOMP_TLS V128 g_xmm[8];
RECOMP_TLS uint32_t g_mxcsr = 0x1f80;
ptrdiff_t g_mem_base;
uint32_t g_icall_trace[ICALL_TRACE_SIZE], g_icall_from[ICALL_TRACE_SIZE];
uint32_t g_icall_trace_idx, g_icall_count;
extern uint32_t g_cpuid_edx1;   // the lifted code's CPUID leaf 1 EDX (recomp_types.h; guest_kernel.inc, cpuidMaskInit)
}

namespace {
std::atomic<uint32_t> displayWidth{1280},displayHeight{720};
std::atomic<uint32_t> renderWidth{0},renderHeight{0};
std::atomic<unsigned> frameLimit{0};
std::string hex(uint32_t va) {
    std::ostringstream out; out << "0x" << std::hex << std::setw(8) << std::setfill('0') << va;
    return out.str();
}
struct GuestStop : std::runtime_error { using std::runtime_error::runtime_error; };
struct State {
    uint32_t eax{}, ecx{}, edx{}, esp{}, ebx{}, esi{}, edi{}, ebp{}, fs{}, gs{}, cur{};
    uint32_t flags[4]{}, mxcsr{0x1f80};
    uint16_t segments[6]{}, cw{0x027f};
    double st[8]{}; int top{};
    uint64_t mm[8]{}; V128 xmm[8]{};
    void save() {
        eax=g_eax; ecx=g_ecx; edx=g_edx; esp=g_esp; ebx=g_ebx; esi=g_esi; edi=g_edi; ebp=g_ebp;
        fs=g_fs_base; gs=g_gs_base; cur=g_cur_func; mxcsr=g_mxcsr;
        flags[0]=g_flag_k; flags[1]=g_flag_a; flags[2]=g_flag_b; flags[3]=g_flag_cf;
        segments[0]=g_seg_cs; segments[1]=g_seg_ds; segments[2]=g_seg_es;
        segments[3]=g_seg_fs; segments[4]=g_seg_gs; segments[5]=g_seg_ss;
        std::memcpy(st,g_st,sizeof st); top=g_fp_top; cw=g_fpu_cw;
        std::memcpy(mm,g_mm,sizeof mm); std::memcpy(xmm,g_xmm,sizeof xmm);
    }
    void load() const {
        g_eax=eax; g_ecx=ecx; g_edx=edx; g_esp=esp; g_ebx=ebx; g_esi=esi; g_edi=edi; g_ebp=ebp;
        g_fs_base=fs; g_gs_base=gs; g_cur_func=cur; g_mxcsr=mxcsr;
        g_flag_k=flags[0]; g_flag_a=flags[1]; g_flag_b=flags[2]; g_flag_cf=flags[3];
        g_seg_cs=segments[0]; g_seg_ds=segments[1]; g_seg_es=segments[2];
        g_seg_fs=segments[3]; g_seg_gs=segments[4]; g_seg_ss=segments[5];
        std::memcpy(g_st,st,sizeof st); g_fp_top=top; g_fpu_cw=cw;
        std::memcpy(g_mm,mm,sizeof mm); std::memcpy(g_xmm,xmm,sizeof xmm);
    }
};
struct Import { std::string name; recomp_func_t function{}; uint64_t calls{}; bool lockFree{}; recomp_func_t freeFunction{}; };
// R36S (NFS_PARALLEL_GUEST, guest CPU state thread-local through RECOMP_TLS): guest threads run lifted
// code in parallel and hold the machine only inside the runtime (imports, overrides, D3D9 sync calls).
// Before, one guest thread ran at a time, so the game's 100 Hz sound thread and the main thread took
// turns on one core. Enabled right before the game's entry point; NFSU2_PARALLEL_GUEST=0 disables it.
bool parallelGuest=false;
// Which guest threads run without the machine ("free"): only those whose entry point is listed in
// NFSU2_PARALLEL_THREADS (default NFS_SOUND_THREAD_ENTRY: 726117 in v1.0, 7263c7 in v1.2, the game's 100 Hz
// sound/streaming thread). The game's main
// thread and its other workers keep taking turns under the machine: x86 orders stores for every other
// core (TSO), ARM does not, and lifted code has no barriers, so threads that hand data to each other
// through plain memory flags (the movie decoder did: a garbage pointer during the EA logo) must not run
// at the same time. The sound thread talks to the game through Win32 mutexes (barriers in the runtime).
thread_local bool freeRunning=false;
std::vector<uint32_t> freeThreadEntries;
// Entry point of the game's 100 Hz sound/streaming thread, one per SPEED2.EXE (exe_addr_map.py maps 0x00726117
// in v1.0 to 0x007263C7 in v1.2). With the v1.0 address on v1.2 the thread never ran free: it took turns with the
// game thread under the machine, which then waited ~6 ms per frame for it (~25 fps instead of ~27) and the
// sound thread was starved.
// FlatOut 2: FMOD 3.75's mixer thread (0x61DB85) and stream thread (0x617A65). Under the machine they were starved by the
// game thread and starved it in turn: on an RK3326 with music, 104 dry spells of the audio queue and 60 frames over 50 ms
// in one race, against 2 and 1 in parallel. NFSU2_PARALLEL_THREADS= (empty) puts them back under the machine.
#define NFS_SOUND_THREAD_ENTRY "61db85,617a65"
std::unique_ptr<GuestMemory> memory;
std::unique_ptr<GuestHeaps> heaps;
// The guest machine lock: FIFO by ticket and recursive per thread, with the
// std::recursive_mutex interface the scheduler code already uses.
//
// std::recursive_mutex is not fair. The game thread releases the machine
// around imports and every 500 us, then asks for it again at once and usually
// wins; the guest audio mixer thread waited behind it, filled its DirectSound
// ring too late, and the mixer replayed stale data ("the sound loops"). The
// same starvation made the Windows build stutter until native32 got a ticket
// lock. Here every unlock hands the machine to the longest waiter.
std::atomic<uint64_t> statMachineLocks{0},statMachineWaits{0},statSyncWaits{0},statSyncNotifies{0};
extern "C" void nfsWaitAdd(int kind,uint64_t ns);
extern "C" bool nfsIsGameThread();
extern "C" void nfsCsWait(uint32_t address,uint64_t ns);
// NFSU2's effect-state capture (src/runtime/fx_cache.c) is not part of this build; FO2_FX_STATS uses the hook to
// count the device calls the effect methods make (nfs_fx_capture, with the effect code below).
extern "C" int nfs_fx_cap_depth = 0;
class MachineMutex {
    std::mutex m_;
    std::condition_variable cv_;
    uint64_t next_=0,serving_=0;
    std::thread::id owner_{};
    unsigned depth_=0;
public:
    void lock(){
        const auto me=std::this_thread::get_id();
        std::unique_lock<std::mutex> l(m_);
        if(owner_==me){++depth_;return;}
        const uint64_t ticket=next_++;
        ++statMachineLocks;
        if(serving_!=ticket){
            ++statMachineWaits;
            const auto t0=std::chrono::steady_clock::now();
            cv_.wait(l,[&]{return serving_==ticket;});
            const uint64_t waited=std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now()-t0).count();
            if(nfsIsGameThread())nfsWaitAdd(2,waited);
            else if(freeRunning){nfsWaitAdd(12,waited);nfsWaitAdd(13,1);}
        }
        owner_=me;depth_=1;
    }
    // True when another thread holds a ticket (is queued for the machine). Called by the owner.
    bool hasWaiters(){std::lock_guard<std::mutex> l(m_);return next_!=serving_+1;}
    bool try_lock(){
        const auto me=std::this_thread::get_id();
        std::lock_guard<std::mutex> l(m_);
        if(owner_==me){++depth_;return true;}
        if(next_!=serving_)return false;
        ++next_;owner_=me;depth_=1;return true;
    }
    // Parallel guest threads (R36S): the owner check, and a full release/re-acquire around guest code.
    bool heldByMe(){std::lock_guard<std::mutex> l(m_);return owner_==std::this_thread::get_id();}
    unsigned releaseAll(){
        unsigned depth;
        {
            std::lock_guard<std::mutex> l(m_);
            if(owner_!=std::this_thread::get_id())return 0;
            depth=depth_;depth_=0;owner_={};++serving_;
            if(next_==serving_)return depth;
        }
        cv_.notify_all();return depth;
    }
    void reacquire(unsigned depth){
        if(!depth)return;
        lock();
        std::lock_guard<std::mutex> l(m_);depth_=depth;
    }
    void unlock(){
        {
            std::lock_guard<std::mutex> l(m_);
            if(--depth_)return;
            owner_={};++serving_;
            if(next_==serving_)return;          // nobody waiting
        }
        cv_.notify_all();
    }
};
MachineMutex machine;
thread_local std::unique_lock<MachineMutex>* machineLease=nullptr;
thread_local uint32_t guestThreadId=1;
std::vector<Import> imports;
std::map<std::string,uint32_t> modules;
thread_local uint32_t lastError=0;
uint32_t imageBase{}, imageSize{}, entry{};
uint32_t resourceRva{},resourceSize{};
// Set and read under the machine lock with no yield in between (lookup -> call):
// plain globals, not thread_local, which cost a TLS descriptor call per COM call.
thread_local uint32_t lastImport{};
std::string hostGameRoot;
std::string guestLanguage="Spanish";
bool guestWidescreen=true;
std::atomic<bool> stopRequested{false};
std::atomic<bool> guestPaused{false};
std::chrono::steady_clock::time_point bootDeadline;
std::string guestThreadFault;
bool timerTestActive=false;std::vector<uint32_t> timerTestCalls;
constexpr uint32_t timerTestAddress=0x7b000010u;
bool generatedTestActive=false;unsigned generatedTestCalls=0;
constexpr uint32_t generatedTestTarget=0x7b000020u;
uint32_t read32(uint32_t va);
// Stall diagnostics: where each guest thread last handed the machine over and
// what it was waiting for, dumped when the game stops presenting frames.
struct GuestThreadTrace {
    std::atomic<uint32_t> func{0},handle{0},esp{0};std::atomic<const char*> wait{nullptr};
    std::array<std::atomic<uint32_t>,16> held{};  // critical sections this thread owns (outermost entries)
    void hold(uint32_t cs){for(auto& slot:held){uint32_t empty=0;if(slot.compare_exchange_strong(empty,cs))return;}}
    void release(uint32_t cs){for(auto& slot:held){uint32_t value=cs;if(slot.compare_exchange_strong(value,0))return;}}
    bool holdsLocks() const {
        for(const auto& slot:held){if(slot.load(std::memory_order_acquire)!=0)return true;}
        return false;
    }
    bool holds(uint32_t cs) const {
        if(!cs)return false;
        for(const auto& slot:held){if(slot.load(std::memory_order_acquire)==cs)return true;}
        return false;
    }
};
std::mutex threadTracesMutex;
std::map<uint32_t,std::shared_ptr<GuestThreadTrace>> threadTraces;
thread_local std::shared_ptr<GuestThreadTrace> threadTrace;
GuestThreadTrace& currentTrace(){
    if(!threadTrace){threadTrace=std::make_shared<GuestThreadTrace>();std::lock_guard<std::mutex> lock(threadTracesMutex);threadTraces[guestThreadId]=threadTrace;}
    return *threadTrace;
}
void forgetThreadTrace(){std::lock_guard<std::mutex> lock(threadTracesMutex);threadTraces.erase(guestThreadId);threadTrace.reset();}
struct WaitScope {
    WaitScope(const char* what,uint32_t handle){auto& trace=currentTrace();trace.wait=what;trace.handle=handle;}
    ~WaitScope(){currentTrace().wait=nullptr;}
};
std::atomic<int64_t> lastPresentMs{0};
int64_t steadyMs(){return std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now().time_since_epoch()).count();}
void startStallWatch(){
    static std::once_flag started;
    std::call_once(started,[]{std::thread([]{
        int64_t reportedFor=0;
        while(!stopRequested.load()){
            std::this_thread::sleep_for(std::chrono::seconds(2));
            int64_t last=lastPresentMs.load(),idle=steadyMs()-last;
            if(guestPaused.load()||idle<12000||reportedFor==last)continue;
            reportedFor=last;
            NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","Guest stall: no frame for %lld s; guest threads:",static_cast<long long>(idle/1000));
            std::lock_guard<std::mutex> lock(threadTracesMutex);
            for(auto& [id,trace]:threadTraces){
                const char* wait=trace->wait.load();uint32_t handle=trace->handle.load();
                std::string detail,held,callers;
                // Read-only peeks at guest memory from this host thread: stable while the guest is stuck.
                if(wait&&!std::strcmp(wait,"EnterCriticalSection")&&memory&&memory->readable(handle,24))
                    detail=" (owner thread "+std::to_string(read32(handle+12))+", count "+std::to_string(read32(handle+8))+")";
                for(auto& slot:trace->held)if(uint32_t cs=slot.load())held+=" "+hex(cs);
                uint32_t esp=trace->esp.load();
                for(unsigned i=0,found=0;memory&&i<256&&found<10;++i){
                    if(!memory->readable(esp+i*4,4))break;
                    uint32_t value=read32(esp+i*4);
                    if(value>=0x401000u&&value<0x75d000u&&recomp_lookup(value)==nullptr){callers+=" "+hex(value);++found;}
                }
                NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","  thread %u at %08x %s %08x%s; holds:%s; stack:%s",id,trace->func.load(),
                    wait?wait:"running",wait?handle:0u,detail.c_str(),held.empty()?" none":held.c_str(),callers.c_str());
            }
        }
    }).detach();});
}
void yieldGuestMachine(unsigned milliseconds=0,std::chrono::steady_clock::time_point deadline={}) {
    if(parallelGuest&&!machine.heldByMe()){if(milliseconds)std::this_thread::sleep_for(std::chrono::milliseconds(milliseconds));return;}
    if(!machineLease||!machineLease->owns_lock())throw GuestStop("Guest scheduler ownership missing");
    // Nothing queued for the machine: a plain yield would only cost an unlock, a syscall and a relock.
    if(!milliseconds&&!machine.hasWaiters())return;
    if(!milliseconds&&currentTrace().holdsLocks())return;
    {auto& trace=currentTrace();trace.func=g_cur_func;trace.esp=g_esp;}
    State saved;saved.save();machineLease->unlock();
    if(deadline!=std::chrono::steady_clock::time_point{})std::this_thread::sleep_until(deadline);
    else if(milliseconds)std::this_thread::sleep_for(std::chrono::milliseconds(milliseconds));else std::this_thread::yield();
    machineLease->lock();saved.load();
}
// Blocking waits for guest synchronization objects. Guest threads only touch events, mutexes and
// critical sections while holding the machine, so: read the generation under the machine, test the
// condition, then waitGuestSync(generation) releases the machine and sleeps until any sync object
// changes (notifyGuestSync) or the timeout expires. This replaces 1 ms polling loops that kept every
// worker waking up and contending for the machine lock (see HANDOVER 6.10).
std::mutex guestSyncMutex;
std::condition_variable guestSyncCv;
std::atomic<uint64_t> guestSyncGeneration{0};
// Threads inside waitGuestSync, changed under guestSyncMutex like the generation: a notify that sees none skips the
// futex wake (the game releases its mutexes and leaves critical sections ~100 times a frame, mostly unwatched); a
// waiter that registers later sees the new generation before it sleeps.
unsigned guestSyncWaiters=0;
uint64_t statSyncNotifiesUnwatched=0;
void notifyGuestSync(){
    ++statSyncNotifies;
    bool watched;
    {std::lock_guard<std::mutex> l(guestSyncMutex);guestSyncGeneration.fetch_add(1);watched=guestSyncWaiters!=0;if(!watched)++statSyncNotifiesUnwatched;}
    if(watched)guestSyncCv.notify_all();
}
// ready (optional) is evaluated under guestSyncMutex without the machine: writers change the object
// under the machine and then call notifyGuestSync (which takes guestSyncMutex), so the change is visible.
// Waiters whose own object did not change keep sleeping instead of queueing for the machine.
template<class Ready>
void waitGuestSync(uint64_t seen,unsigned maxMilliseconds,Ready ready){
    ++statSyncWaits;
    if(parallelGuest&&!machine.heldByMe()){
        std::unique_lock<std::mutex> l(guestSyncMutex);
        ++guestSyncWaiters;
        guestSyncCv.wait_for(l,std::chrono::milliseconds(maxMilliseconds),[&]{return stopRequested.load()||(guestSyncGeneration.load()!=seen&&ready());});
        --guestSyncWaiters;
        return;
    }
    if(!machineLease||!machineLease->owns_lock())throw GuestStop("Guest scheduler ownership missing");
    State saved;saved.save();machineLease->unlock();
    {
        std::unique_lock<std::mutex> l(guestSyncMutex);
        ++guestSyncWaiters;
        guestSyncCv.wait_for(l,std::chrono::milliseconds(maxMilliseconds),[&]{return stopRequested.load()||(guestSyncGeneration.load()!=seen&&ready());});
        --guestSyncWaiters;
    }
    machineLease->lock();saved.load();
}
void waitGuestSync(uint64_t seen,unsigned maxMilliseconds){waitGuestSync(seen,maxMilliseconds,[]{return true;});}
void checkGuestProgress() {
    while(guestPaused.load()&&!stopRequested.load())yieldGuestMachine(20);  // sleeps when not holding the machine
    if(stopRequested.load())throw GuestStop("Guest execution cancelled");
    // Imports and lifted back edges can reach this hook many times per frame.
    // Keep cancellation immediate, but amortize full register saves and native
    // scheduler handovers over a short time slice rather than every call.
    // One time slice for whichever guest thread holds the machine.
    static thread_local unsigned checkpoints=0;
    static thread_local auto nextYield=std::chrono::steady_clock::time_point::min();
    if((++checkpoints&63u)==0){
        auto now=std::chrono::steady_clock::now();
        if(bootDeadline!=std::chrono::steady_clock::time_point::max()&&now>bootDeadline)throw GuestStop("CRT bring-up time budget reached at "+hex(g_cur_func));
        // Time slicing only matters while threads take turns; parallel guest code holds no machine.
        if(now>=nextYield&&(!parallelGuest||machine.heldByMe())){
            // FO2_YIELD_WITH_LOCKS=1 (test): hand the machine over even while this thread holds a guest critical section
            static const bool yieldWithLocks=[]{const char* e=std::getenv("FO2_YIELD_WITH_LOCKS");return e&&e[0]=='1';}();
            if(yieldWithLocks||!currentTrace().holdsLocks()){
                if(machine.hasWaiters())yieldGuestMachine();
                nextYield=std::chrono::steady_clock::now()+std::chrono::microseconds(500);
            }
        }
    }
    if(!guestThreadFault.empty())throw GuestStop(guestThreadFault);
}
constexpr uint32_t importBase = 0x7f000000u;
constexpr uint32_t stackBase = 0x20000000u, stackSize = 16u << 20, tib = 0x21000000u;

void* ptr(uint32_t va, uint64_t bytes) { return memory->address(va, bytes); }
uint32_t read32(uint32_t va) { uint32_t v; std::memcpy(&v, ptr(va,4),4); return v; }
void write32(uint32_t va, uint32_t v) { std::memcpy(ptr(va,4),&v,4); }
uint32_t arg(uint32_t index) { return read32(g_esp + 4 + index*4); }
void ret(uint32_t value, uint32_t argc) { g_eax=value; g_esp+=4+argc*4; }
thread_local uint32_t stackTib=0, stackLow=0, stackHigh=0, stackMinEsp=UINT32_MAX;
thread_local bool stackOutsideLogged=false;
void sampleGuestStack() {
    if (!g_fs_base || !memory || !memory->readable(g_fs_base, 12)) return;
    if (stackTib != g_fs_base) {
        stackTib = g_fs_base;
        stackLow = read32(g_fs_base + 8);
        stackHigh = read32(g_fs_base + 4);
        stackMinEsp = stackHigh;
        stackOutsideLogged = false;
    }
    if (g_esp < stackLow || g_esp > stackHigh) {
        if (!stackOutsideLogged) {
            stackOutsideLogged = true;
            NFS_RUNTIME_LOG(ANDROID_LOG_ERROR, "NFSU2", "Guest ESP outside TIB stack: esp=%08x range=%08x-%08x tid=%u",
                            g_esp, stackLow, stackHigh, guestThreadId);
        }
        return;
    }
    if (g_esp < stackMinEsp) stackMinEsp = g_esp;
}
std::string guestString(uint32_t address) {
    if(!address) return {};
    std::string s;
    for(uint32_t i=0;i<32768;++i) {
        char c=*static_cast<char*>(ptr(address+i,1));
        if(!c) return s;
        s.push_back(c);
    }
    throw GuestStop("Unterminated guest string at "+hex(address));
}
std::string lower(std::string s) {
    std::transform(s.begin(),s.end(),s.begin(),[](unsigned char c){return char(std::tolower(c));}); return s;
}
uint32_t allocate(uint32_t bytes) {
    uint32_t result=heaps->alloc(GuestHeaps::process,8,bytes);
    if(!result) throw GuestStop("Guest allocator exhausted");
    return result;
}
// PE static TLS is separate from the Win32 TlsAlloc/TlsGetValue slots.
// FlatOut's networking library reads its module block through FS:[0x2c].
constexpr uint32_t tebStaticTlsOffset = 0x2c;
constexpr uint32_t staticTlsVectorBytes = 16;
std::vector<unsigned char> peTlsTemplate;
void initializeStaticTLS(uint32_t threadTib) {
    if (peTlsTemplate.empty()) return;
    const uint32_t vector = allocate(staticTlsVectorBytes + uint32_t(peTlsTemplate.size()));
    const uint32_t data = vector + staticTlsVectorBytes;
    std::memcpy(ptr(data, peTlsTemplate.size()), peTlsTemplate.data(), peTlsTemplate.size());
    write32(vector, data);
    write32(threadTib + tebStaticTlsOffset, vector);
}
void releaseStaticTLS(uint32_t threadTib) {
    if (const uint32_t vector = read32(threadTib + tebStaticTlsOffset)) {
        heaps->free(GuestHeaps::process, vector);
        write32(threadTib + tebStaticTlsOffset, 0);
    }
}
// A failed check is logged, not fatal: only the online menu needs static TLS, the rest of the game runs without it.
void testStaticTLS(uint32_t mainTib) {
    if (peTlsTemplate.empty()) return;
    const uint32_t otherTib = allocate(4096);
    initializeStaticTLS(otherTib);
    const char* problem = nullptr;
    const uint32_t mainVector = read32(mainTib + tebStaticTlsOffset);
    const uint32_t otherVector = read32(otherTib + tebStaticTlsOffset);
    if (!mainVector || !otherVector) problem = "missing PE static TLS vector";
    else {
        const uint32_t first = read32(mainVector);
        const uint32_t second = read32(otherVector);
        if (!first || !second || first == second ||
            std::memcmp(ptr(first, peTlsTemplate.size()), peTlsTemplate.data(), peTlsTemplate.size()) ||
            std::memcmp(ptr(second, peTlsTemplate.size()), peTlsTemplate.data(), peTlsTemplate.size()))
            problem = "PE static TLS template/isolation failed";
        else {
            *static_cast<unsigned char*>(ptr(second, 1)) ^= 0xff;
            if (*static_cast<unsigned char*>(ptr(first, 1)) != peTlsTemplate.front()) problem = "PE static TLS blocks alias";
        }
    }
    releaseStaticTLS(otherTib);
    heaps->free(GuestHeaps::process, otherTib);
    if (problem) {
        NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","PE static TLS self-test: %s (online play may not work)",problem);
        std::printf("[FO2] warning: PE static TLS self-test: %s (online play may not work)\n",problem);
        return;
    }
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","PE static TLS template and per-thread isolation passed");
}
void unsupported() {
    uint32_t index = (lastImport-importBase)/16;
    throw GuestStop("HLE pendiente: " + imports.at(index).name + " desde " + hex(g_cur_func));
}
void getVersion() {
    uint32_t out = arg(0), bytes=read32(out);
    if (bytes != 148 && bytes != 156) { ret(0,1); return; }
    std::memset(ptr(out+4,bytes-4),0,bytes-4);
    write32(out+4,5); write32(out+8,1); write32(out+12,2600); write32(out+16,2);
    if (bytes==156) { auto* p=static_cast<unsigned char*>(ptr(out+148,8)); p[6]=1; }
    ret(1,1);
}
// guest_modules.inc (game DLLs run as lifted code) needs callGuest, so it comes later.
uint32_t loadGuestModule(const std::string& name);
bool freeGuestModule(uint32_t handle);
uint32_t guestModuleHandle(const std::string& name);
bool guestModuleExport(uint32_t handle,const std::string& name,uint32_t& va);
bool isGuestModule(uint32_t handle);
void moduleHandle() {
    if(!arg(0)) { ret(imageBase,1); return; }
    auto name=lower(guestString(arg(0)));
    auto separator=name.find_last_of("/\\"); if(separator!=std::string::npos) name=name.substr(separator+1);
    if(name.find('.')==std::string::npos) name+=".dll";
    if(uint32_t loaded=guestModuleHandle(name)) { ret(loaded,1); return; }
    auto module=modules.find(name);
    static std::set<std::string> loggedLookups;
    if(loggedLookups.insert(name).second)
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Module lookup %s",name.c_str());
    if(module==modules.end()) lastError=126;
    ret(module==modules.end()?0:module->second,1);
}
void heapCreate() {
    ret(heaps->create(arg(0),arg(1),arg(2)),3);
}
void heapAlloc() { ret(heaps->alloc(arg(0),arg(1),arg(2)),3); }
void heapFree() { ret(heaps->free(arg(0),arg(2)),3); }
void heapRealloc() { ret(heaps->realloc(arg(0),arg(1),arg(2),arg(3)),4); }
void heapSize() { ret(heaps->size(arg(0),arg(2)),3); }
void heapDestroy() { ret(heaps->destroy(arg(0)),1); }
void getProcessHeap() { ret(GuestHeaps::process,0); }
void getProcAddress();
thread_local uint32_t qpcStreak=0;  // consecutive QueryPerformanceCounter reads (guest_kernel.inc)
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
thread_local uint32_t d3dToken{};
void direct3DCreate(){ret(createGuestD3D9(arg(0)),1);}
void freeD3DGuest(uint32_t address){heaps->free(GuestHeaps::process,address);}
void serviceGuestSound();
// D3D9 methods read at most args[0..9]: copy 12.
extern "C" int nfs_fx_cap_depth;
extern "C" void nfs_fx_capture(uint32_t token,const uint32_t* args,uint32_t count,int deferred);
void guestFrameLog();void guestFramePresented();   // guest_kernel.inc
extern "C" void fo2Autosteer();   // FO2_AUTOSTEER (tests), below (C name: this is inside a namespace)
extern "C" void fo2FxStatsFrame();   // FO2_FX_STATS (diagnostics), below
void d3dDispatch(){uint32_t args[32];std::memcpy(args,ptr(g_esp+4,48),48);uint32_t count=0;uint32_t token=d3dToken;
    // Every Present lands here (d3dDispatchFromCallVa too): the game clock's frame boundary (guest_kernel.inc).
    if(token==0x7e002110u){guestFrameLog();guestFramePresented();fo2Autosteer();fo2FxStatsFrame();}
    if(__builtin_expect(nfs_fx_cap_depth!=0,0))nfs_fx_capture(token,nullptr,0,0);  // effect state memo: not replayable
    // Fast path: a queued (or filtered) call other than Present returns straight away.
    if(parallelGuest&&token!=0x7e002110u){uint32_t result;
        if(dispatchGuestD3D9TryDefer(token,args,&count,&result)){qpcStreak=0;ret(result,count);return;}}
    qpcStreak=0;  // drawing: not a busy-wait (see performanceCounter)
    static uint64_t bridgeCalls=0;static std::chrono::nanoseconds bridgeTime{},presentTime{};
    // Time one call in 64 (and every Present) so the statistic does not cost
    // two clock reads on each of the ~40k calls in a race frame; the stack-depth
    // sample (a guest memory map lookup) follows the same rate.
    bool timed=(++bridgeCalls&63u)==0||token==0x7e002110u;
    if(timed&&!parallelGuest)sampleGuestStack();  // reads the guest page map: not without the machine
    std::chrono::steady_clock::time_point bridgeStart;if(timed)bridgeStart=std::chrono::steady_clock::now();uint32_t result;
    try{
        if(!parallelGuest)result=dispatchGuestD3D9(token,args,&count);
        else if(token!=0x7e002110u||!dispatchGuestD3D9TryDefer(token,args,&count,&result)){  // others: tried above
            // Synchronous D3D9 call: the bridge allocates guest memory (heaps): needs the machine.
            if(!freeRunning)result=dispatchGuestD3D9(token,args,&count);
            else{
                machine.lock();
                try{result=dispatchGuestD3D9(token,args,&count);}catch(...){machine.unlock();throw;}
                machine.unlock();
            }
        }
    }catch(...){
        NFS_RUNTIME_LOG(ANDROID_LOG_ERROR,"NFSU2","D3D9 guest caller=%08x stack=%08x token=%08x self=%08x",g_cur_func,g_esp,token,args[0]);throw;}
    if(timed){auto spent=std::chrono::steady_clock::now()-bridgeStart;bridgeTime+=token==0x7e002110u?spent:spent*64;presentTime+=token==0x7e002110u?spent:std::chrono::nanoseconds{};}
    if(token==0x7e002110u){
        nfs_widescreen_apply_frame_rate();
        lastPresentMs=steadyMs();
        startStallWatch();
        // Diagnostics: NFSU2_IMPORT_STATS=1 logs the most-called imports (per frame) every 600 frames.
        static const bool importStats=std::getenv("NFSU2_IMPORT_STATS")!=nullptr;
        static unsigned statFrames=0;static std::vector<uint64_t> lastCalls;
        if(importStats&&++statFrames%600==0){
            lastCalls.resize(imports.size());
            std::vector<std::pair<uint64_t,size_t>> rows;
            for(size_t i=0;i<imports.size();++i){rows.push_back({imports[i].calls-lastCalls[i],i});lastCalls[i]=imports[i].calls;}
            std::sort(rows.rbegin(),rows.rend());
            static uint64_t l0=0,l1=0,l2=0,l3=0;
            static uint64_t l4=0;
            NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","sync stats: machine locks %.1f/frame (%.1f waited), guest sync waits %.1f/frame, notifies %.1f/frame (%.1f with nobody waiting)",
                (statMachineLocks-l0)/600.0,(statMachineWaits-l1)/600.0,(statSyncWaits-l2)/600.0,(statSyncNotifies-l3)/600.0,(statSyncNotifiesUnwatched-l4)/600.0);
            l0=statMachineLocks;l1=statMachineWaits;l2=statSyncWaits;l3=statSyncNotifies;l4=statSyncNotifiesUnwatched;
            for(size_t i=0;i<rows.size()&&i<12&&rows[i].first;++i)
                NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","import stats: %s %.1f/frame%s",imports[rows[i].second].name.c_str(),rows[i].first/600.0,imports[rows[i].second].lockFree?" (lock-free)":"");
        }
    }
    if(token==0x7e002110u&&result==0){
#if defined(NFS_R36S)
        static unsigned appliedLimit=0;static auto nextFrame=std::chrono::steady_clock::now();
        unsigned cap=frameLimit.load(std::memory_order_relaxed);
        auto now=std::chrono::steady_clock::now();
        if(cap!=appliedLimit){appliedLimit=cap;nextFrame=now;}
        // Next deadline one period after the previous one, but never in the past: a frame that ran late
        // starts the next period now. (It used to reset only after falling 200 ms behind and then sleep a
        // whole period: at 5 fps that slept 33 ms every other frame.)
        if(cap){nextFrame=std::max(nextFrame+std::chrono::nanoseconds(1000000000ull/cap),now);
            if(nextFrame>now){std::this_thread::sleep_until(nextFrame);if(nfsIsGameThread())nfsWaitAdd(9,std::chrono::duration_cast<std::chrono::nanoseconds>(nextFrame-now).count());}}
#else
        static FramePacer pacer;
        auto now=std::chrono::steady_clock::now();
        auto deadline=pacer.deadline(now,frameLimit.load(std::memory_order_relaxed));
        // The renderer has returned; guest audio/streaming workers can use the
        // machine while this thread waits. Late frames incur no extra delay.
        if(deadline>now)yieldGuestMachine(0,deadline);
#endif
        static unsigned frames=0;static uint64_t totalFrames=0;static auto since=std::chrono::steady_clock::now();
        ++totalFrames;
        if(++frames==120){serviceGuestSound();auto now=std::chrono::steady_clock::now();double seconds=std::chrono::duration<double>(now-since).count();
            uint32_t stackUsed=(stackHigh>stackMinEsp)?stackHigh-stackMinEsp:0;
            uint32_t stackSize=(stackHigh>stackLow)?stackHigh-stackLow:0;
            NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest D3D9 frame=%llu %.1f FPS over %.2f seconds; bridge ~%.2f ms/frame (present %.2f), %.0f calls/frame; guest stack %u/%u KiB",
                static_cast<unsigned long long>(totalFrames),frames/seconds,seconds,double(bridgeTime.count())/1e6/frames,double(presentTime.count())/1e6/frames,double(bridgeCalls)/frames,stackUsed/1024,stackSize/1024);
            frames=0;since=now;bridgeTime=presentTime=std::chrono::nanoseconds{};bridgeCalls=0;}
    }ret(result,count);}
#endif
// threadStart: a thread procedure may be stdcall or cdecl; Windows exits the thread right after either.
uint32_t callGuest(uint32_t va,const std::vector<uint32_t>& args,uint32_t cleanup=0,bool threadStart=false);
#include "guest_threads.inc"
#include "guest_files.inc"
#include "guest_kernel.inc"
#include "guest_input.inc"
#include "guest_audio.inc"
#include "guest_network.inc"
#include "win32_extra_imports.inc"
#include "fo2_msvcrt.inc"
#include "fo2_imports.inc"
void testGuestScheduling(){
    State original;original.save();uint32_t savedError=lastError,savedTLS=tlsValues[1087];
    g_eax=0x11223344;g_fs_base=0x21000000;g_st[0]=123.5;g_xmm[7].u64[0]=0x123456789abcdef0ull;
    lastError=111;tlsValues[1087]=0x55;
    bool done=false;std::string failure;
    std::thread worker([&]{
        std::unique_lock<MachineMutex> lease(machine);machineLease=&lease;guestThreadId=9000;
        State fresh;fresh.eax=0xaabbccdd;fresh.fs=0xdead1000;fresh.st[0]=-456.25;fresh.xmm[7].u64[0]=0xfedcba9876543210ull;fresh.load();
        lastError=222;tlsValues[1087]=0xaa;
        try{for(unsigned i=0;i<100;++i){checkGuestProgress();yieldGuestMachine();
            if(g_eax!=0xaabbccdd||g_fs_base!=0xdead1000||g_st[0]!=-456.25||g_xmm[7].u64[0]!=0xfedcba9876543210ull||lastError!=222||tlsValues[1087]!=0xaa)
                throw GuestStop("Guest worker context was not isolated");}}
        catch(const std::exception& error){failure=error.what();}
        forgetThreadTrace();done=true;machineLease=nullptr;
    });
    try{while(!done){checkGuestProgress();yieldGuestMachine(0,std::chrono::steady_clock::now()+std::chrono::milliseconds(1));
        if(g_eax!=0x11223344||g_fs_base!=0x21000000||g_st[0]!=123.5||g_xmm[7].u64[0]!=0x123456789abcdef0ull||lastError!=111||tlsValues[1087]!=0x55)
            failure="Main guest context was not preserved during handover";
    }}catch(const std::exception& error){failure=error.what();}
    machineLease->unlock();worker.join();machineLease->lock();original.load();lastError=savedError;tlsValues[1087]=savedTLS;
    if(!failure.empty())throw GuestStop(failure);
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest scheduler passed 100 handovers with separate integer, FS, x87, XMM, TLS and last-error state");
}
void testGuestSoundCaps(){
    State saved;saved.save();
    uint32_t output=allocate(96),device=createSoundObject(1);
    write32(output,96);
    uint32_t result=callGuest(soundMethodBase+0x1000+4*16,{device,output});
    bool ok=result==0&&read32(output)==96&&read32(output+4)==0xf1f&&read32(output+8)==100&&
        read32(output+12)==200000&&read32(output+16)==1&&read32(output+20)==0;
    callGuest(soundMethodBase+0x1000+2*16,{device});heaps->free(GuestHeaps::process,output);saved.load();
    if(!ok)throw GuestStop("DirectSound PCM capabilities regression");
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSMW","DirectSound caps passed: mono/stereo, 8/16-bit, continuous rates, software buffers and guest ABI");
}
recomp_func_t resolveFunction(const std::string& dll, const std::string& name) {
    if((dll=="shfolder.dll"||dll=="shell32.dll")&&name=="SHGetFolderPathA")return shellFolderPath;
    if(dll=="dsound.dll"&&(name=="#1"||name=="DirectSoundCreate"))return directSoundCreate;
    if(dll=="dinput8.dll"&&name=="DirectInput8Create")return directInputCreate;
    if(dll=="gdi32.dll"&&name=="DeleteObject")return deleteGdiObject;
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
    if(dll=="d3d9.dll"&&name=="Direct3DCreate9")return direct3DCreate;
#endif
    if(dll=="advapi32.dll"&&name=="RegOpenKeyA")return regOpenKeyA;
    if(dll=="advapi32.dll"&&name=="RegOpenKeyExA")return regOpenKeyExA;
    if(dll=="advapi32.dll"&&name=="RegCloseKey")return regCloseKey;
    if(dll=="advapi32.dll"&&name=="RegQueryValueExA")return regQueryValueExA;
    if(dll=="advapi32.dll"&&name=="RegSetValueExA")return regSetValueExA;
    if(dll=="ws2_32.dll"||dll=="wsock32.dll"){auto found=networkFunctions.find(name);if(found!=networkFunctions.end())return found->second;}
    if(dll=="netapi32.dll"&&name=="Netbios")return netbios;
    if(dll=="tapi32.dll"&&name=="lineInitialize")return lineInitialize;
    if(dll=="tapi32.dll"&&name=="lineShutdown")return lineShutdown;
    if(dll=="user32.dll") {auto found=windowFunctions.find(name);if(found!=windowFunctions.end())return found->second;}
    if(dll=="winmm.dll") {auto found=timerFunctions.find(name);if(found!=timerFunctions.end())return found->second;}
    if (dll == "kernel32.dll") {
        auto resource=resourceFunctions.find(name);if(resource!=resourceFunctions.end())return resource->second;
        auto file=fileFunctions.find(name);if(file!=fileFunctions.end())return file->second;
        auto kernel=kernelFunctions.find(name); if(kernel!=kernelFunctions.end()) return kernel->second;
        if (name=="GetVersionExA") return getVersion;
        if (name=="GetModuleHandleA") return moduleHandle;
        if (name=="HeapCreate") return heapCreate;
        if (name=="HeapAlloc") return heapAlloc;
        if (name=="HeapFree") return heapFree;
        if (name=="HeapReAlloc") return heapRealloc;
        if (name=="HeapSize") return heapSize;
        if (name=="HeapDestroy") return heapDestroy;
        if (name=="GetProcessHeap") return getProcessHeap;
    }
    {auto found=win32x::functions.find(dll+"!"+name);if(found!=win32x::functions.end())return found->second;}
    {auto found=fo2::functions.find(dll+"!"+name);if(found!=fo2::functions.end())return found->second;}
    {auto found=fo2::exeFunctions.find(dll+"!"+name);if(found!=fo2::exeFunctions.end())return found->second;}
    return unsupported;
}
void getProcAddress() {
    uint32_t module=arg(0),namePointer=arg(1);
    auto found=std::find_if(modules.begin(),modules.end(),[&](auto& m){return m.second==module;});
    auto name=namePointer<=0xffff?"#"+std::to_string(namePointer):guestString(namePointer);
    if(uint32_t va;found==modules.end()&&guestModuleExport(module,name,va)) { ret(va,2); return; }
    if(found==modules.end()) { lastError=isGuestModule(module)?127:126; ret(0,2); return; }
    auto full=found->first+"!"+name;
    for(uint32_t i=0;i<imports.size();++i) if(imports[i].name==full) { ret(importBase+i*16,2); return; }
    // Only advertise exports that are actually implemented, not permissive stubs.
    auto fn=resolveFunction(found->first,name);
    if(fn==unsupported) { lastError=127; ret(0,2); return; }
    uint32_t va=importBase+uint32_t(imports.size())*16;
    imports.push_back({full,fn}); ret(va,2);
}

template<class T> T fileStruct(const std::vector<unsigned char>& file, uint64_t offset) {
    if (offset > file.size() || sizeof(T) > file.size()-offset) throw GuestStop("Truncated PE structure");
    T value{}; std::memcpy(&value,file.data()+offset,sizeof value); return value;
}
void moduleRange(uint32_t size, uint32_t rva, uint64_t bytes) {
    if (rva > size || bytes > uint64_t(size)-rva) throw GuestStop("PE image range invalid");
}
std::string moduleString(uint32_t base, uint32_t size, uint32_t rva) {
    moduleRange(size,rva,1); std::string value;
    for (uint32_t i=rva; i<size && value.size()<512; ++i) {
        char c = *static_cast<char*>(ptr(base+i,1)); if (!c) return value; value.push_back(c);
    }
    throw GuestStop("Unterminated PE import name");
}
void imageRange(uint32_t rva, uint64_t bytes) { moduleRange(imageSize,rva,bytes); }
struct PendingModuleImport{uint32_t slot;std::string dll,name;};
std::vector<PendingModuleImport> pendingModuleImports;  // bound by bindGuestModuleImports (guest_modules.inc)
bool isGuestModuleName(const std::string& name);
// Writes an import token into every IAT slot of a mapped image (the exe or a game DLL).
// One import slot (IAT entry) bound by name: from a PE import table, or from the lifted exe's profile.
void bindImportSlot(uint32_t slot, std::string dll, const std::string& name) {
    std::transform(dll.begin(),dll.end(),dll.begin(),[](unsigned char c){return char(std::tolower(c));});
    if(!modules.count(dll)) modules[dll]=0x71000000u+uint32_t(modules.size())*0x10000u;
    if (isGuestModuleName(dll)) { pendingModuleImports.push_back({slot,dll,name}); write32(slot,0); return; }
    // A data import: the slot holds the variable's address (msvcrt's Pentium FDIV flag, 0 = no workaround).
    if (dll=="msvcrt.dll" && name=="_adjust_fdiv") { write32(slot,allocate(4)); return; }
    if (imports.size()>=4096) throw GuestStop("Too many PE imports");
    uint32_t va=importBase+uint32_t(imports.size())*16;
    imports.push_back({dll+"!"+name,resolveFunction(dll,name)});
    write32(slot,va);
}
void bindImports(uint32_t base, uint32_t size, uint32_t directoryRva, uint32_t directorySize) {
    moduleRange(size,directoryRva,directorySize);
    bool terminated=false;
    for (uint32_t offset=0; uint64_t(offset)+sizeof(pe_import_descriptor)<=directorySize; offset+=sizeof(pe_import_descriptor)) {
        pe_import_descriptor descriptor{};
        std::memcpy(&descriptor,ptr(base+directoryRva+offset,sizeof descriptor),sizeof descriptor);
        if (!descriptor.Name && !descriptor.FirstThunk) { terminated=true; break; }
        auto dll=moduleString(base,size,descriptor.Name);
        uint32_t names=descriptor.OriginalFirstThunk ? descriptor.OriginalFirstThunk : descriptor.FirstThunk;
        for (uint32_t i=0;;++i) {
            uint64_t nameRva=uint64_t(names)+i*4ull, iatRva=uint64_t(descriptor.FirstThunk)+i*4ull;
            if (nameRva>UINT32_MAX || iatRva>UINT32_MAX) throw GuestStop("PE thunk overflow");
            moduleRange(size,uint32_t(nameRva),4); moduleRange(size,uint32_t(iatRva),4);
            uint32_t thunk=read32(base+uint32_t(nameRva)); if (!thunk) break;
            std::string name;
            if (thunk&PE_ORDINAL_FLAG) name="#"+std::to_string(thunk&0xffff);
            else { moduleRange(size,thunk,3); name=moduleString(base,size,thunk+2); }
            bindImportSlot(base+uint32_t(iatRva),dll,name);
        }
    }
    if (!terminated) throw GuestStop("Unterminated PE import descriptors");
}
extern "C" const char nfs_exe_lifted_from[] __attribute__((weak));   // recomp_variant.c
// The launcher (ports/r36s/package/NFSU2.sh) finds this string in the binary to check the exe before starting.
extern "C" __attribute__((used)) const char nfs_exe_built_for[] = NFS_EXE_BUILT_FOR;
extern "C" void d3d9AddNotice(const char* text, uint32_t rgba, int seconds);   // d3d9_gles.cpp: a message over the first seconds
void loadImage(const char* path) {
    std::ifstream stream(path,std::ios::binary);
    if (!stream) throw GuestStop("Cannot open game PE");
    std::vector<unsigned char> file((std::istreambuf_iterator<char>(stream)),{});
    auto dos=fileStruct<pe_dos_header>(file,0);
    if (dos.e_magic!=0x5a4d || dos.e_lfanew<0) throw GuestStop("Invalid DOS header");
    auto nt=fileStruct<pe_nt_headers32>(file,dos.e_lfanew);
    if (nt.Signature!=0x4550 || nt.FileHeader.Machine!=0x14c || nt.OptionalHeader.Magic!=0x10b ||
        nt.FileHeader.SizeOfOptionalHeader<sizeof(pe_opt_header32)) throw GuestStop("Expected x86 PE32");
    auto opt=nt.OptionalHeader; imageBase=opt.ImageBase; imageSize=opt.SizeOfImage>0x600000u?fo2exe::kSizeOfImage:std::max(opt.SizeOfImage,fo2exe::kSizeOfImage);   // never over d3dx9_30.dll (0xA00000)
    resourceRva=opt.DataDirectory[2].VirtualAddress;resourceSize=opt.DataDirectory[2].Size;
    // The lifted code needs the data of the exe it was lifted from at the same addresses. Other copies of the same
    // build (GOG, Steam, retail patch 1.2) differ in their headers, wrapper, import table or a few strings: their
    // data pages are compared with the lifted exe's (fo2_exe_profile.h) once mapped, and their imports are bound
    // from that profile. A copy whose data mostly differs (another build, or packed / encrypted) is refused.
    if (imageBase!=0x400000) throw GuestStop("PE layout does not match the lifted " NFS_EXE_NAME " code");
    memory->commit(imageBase,imageSize);
    imageRange(0,opt.SizeOfHeaders);
    if (opt.SizeOfHeaders>file.size()) throw GuestStop("Truncated PE headers");
    std::memcpy(ptr(imageBase,opt.SizeOfHeaders),file.data(),opt.SizeOfHeaders);
    uint64_t sections=uint64_t(dos.e_lfanew)+24+nt.FileHeader.SizeOfOptionalHeader;
    for (uint32_t i=0;i<nt.FileHeader.NumberOfSections;++i) {
        auto sec=fileStruct<pe_section_header>(file,sections+i*sizeof(pe_section_header));
        if (uint64_t(sec.VirtualAddress)+std::max(sec.VirtualSize,sec.SizeOfRawData)>imageSize) continue;   // a wrapper's section past the image
        imageRange(sec.VirtualAddress,std::max(sec.VirtualSize,sec.SizeOfRawData));
        if (uint64_t(sec.PointerToRawData)+sec.SizeOfRawData>file.size()) throw GuestStop("Truncated PE section");
        std::memcpy(ptr(imageBase+sec.VirtualAddress,sec.SizeOfRawData),file.data()+sec.PointerToRawData,sec.SizeOfRawData);
    }
    unsigned dataDiff=0,codeDiff=0,otherDiff=0,dataPages=0,codePages=0;std::string diffList;
    for (const auto& page:fo2exe::kPages) {
        uint64_t h=0xcbf29ce484222325ull;const auto* p=static_cast<const uint8_t*>(ptr(page.va,0x1000));
        for (unsigned i=0;i<0x1000;++i) h=(h^p[i])*0x100000001b3ull;
        dataPages+=page.kind==1;codePages+=page.kind==2;
        if (h==page.hash) continue;
        (page.kind==1?dataDiff:page.kind==2?codeDiff:otherDiff)++;
        if (diffList.size()<160) { char b[16]; std::snprintf(b,sizeof b," %08x",page.va); diffList+=b; }
    }
    const bool sameStamp=nt.FileHeader.TimeDateStamp==fo2exe::kTimeDateStamp;
    const bool entryLifted=recomp_lookup(imageBase+opt.AddressOfEntryPoint)!=nullptr;
    const bool exact=!dataDiff&&!codeDiff&&!otherDiff&&sameStamp&&opt.AddressOfEntryPoint==fo2exe::kEntryRva;
    static const bool anyExe=[]{const char* e=std::getenv("FO2_ANY_EXE");return e&&e[0]=='1';}();
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","[FO2 EXE] %zu bytes, build stamp %08x (lifted %08x), entry %08x; pages differing: data %u of %u, code %u of %u, other %u%s%s",
        file.size(),nt.FileHeader.TimeDateStamp,fo2exe::kTimeDateStamp,imageBase+opt.AddressOfEntryPoint,dataDiff,dataPages,codeDiff,codePages,otherDiff,
        diffList.empty()?"":"; at",diffList.c_str());
    // The lifted code reads nothing of .text but the game's switch tables: over a copy whose code differs (a DRM wrapper
    // encrypts it, a protected retail copy rewrites functions), they are written back from the lifted exe.
    if (codeDiff) {
        for (const auto& table:fo2exe::kTextTables) std::memcpy(ptr(table.va,table.size),fo2exe::kTextTableBytes+table.offset,table.size);
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","[FO2 EXE] code differs: %zu switch tables written back",sizeof fo2exe::kTextTables/sizeof fo2exe::kTextTables[0]);
    }
    if (dataDiff>12 && !anyExe)
        throw GuestStop("[FO2 EXE] unsupported FlatOut2.exe: "+std::to_string(dataDiff)+" of "+std::to_string(dataPages)+" data pages and "+
                        std::to_string(codeDiff)+" of "+std::to_string(codePages)+" code pages differ from the 1.2 build the port was made from (another version, or a packed or encrypted exe). FO2_ANY_EXE=1 tries it anyway.");
    entry=imageBase+(entryLifted?opt.AddressOfEntryPoint:fo2exe::kEntryRva);
    peTlsTemplate.clear();
    constexpr unsigned peTlsDirectoryIndex = 9;
    constexpr uint32_t peTlsDirectoryBytes = 24;
    if (const auto tls = opt.DataDirectory[peTlsDirectoryIndex]; tls.Size) {
        if (tls.Size < peTlsDirectoryBytes) throw GuestStop("Invalid PE TLS directory");
        imageRange(tls.VirtualAddress, peTlsDirectoryBytes);
        const uint32_t directory = imageBase + tls.VirtualAddress;
        const uint32_t start = read32(directory);
        const uint32_t end = read32(directory + 4);
        const uint32_t index = read32(directory + 8);
        const uint32_t callbacks = read32(directory + 12);
        const uint32_t zeroFill = read32(directory + 16);
        if (end < start || uint64_t(end - start) + zeroFill > 65536)
            throw GuestStop("Invalid PE TLS template");
        const uint32_t initializedBytes = end - start;
        imageRange(index - imageBase, 4);
        if (callbacks) {
            imageRange(callbacks - imageBase, 4);
            if (read32(callbacks)) throw GuestStop("PE TLS callbacks unsupported");
        }
        peTlsTemplate.assign(std::max(1u, initializedBytes + zeroFill), 0);
        if (initializedBytes) {
            imageRange(start - imageBase, initializedBytes);
            std::memcpy(peTlsTemplate.data(), ptr(start, initializedBytes), initializedBytes);
        }
        write32(index, 0); // The executable is the only module with static TLS.
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","PE static TLS: %u initialized, %u zero-fill bytes, module index 0",
                        initializedBytes, zeroFill);
    }
    // Guest VAs stay fixed; the 64-bit host base is ADDR's offset. No PE
    // relocation toward the host address and no executable x86 mapping.
    if (exact) {
        auto directory=opt.DataDirectory[PE_DIR_IMPORT];
        bindImports(imageBase,imageSize,directory.VirtualAddress,directory.Size);
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","%s %s matches the lifted code",NFS_EXE_NAME,NFS_EXE_ID);
    } else {
        for (const auto& import:fo2exe::kImports) bindImportSlot(import.slot,import.dll,import.name);
        NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","[FO2 EXE] not the exe the port was made from (%s): imports bound from its profile",NFS_EXE_ID);
        d3d9AddNotice("This FlatOut2.exe is not the tested version (GOG / Zoom v2.1.0.9).\n"
                      "The game should work. If you meet a bug, please open an issue:\n"
                      "github.com/badcats72/flatout2-portmaster/issues (with log.txt)",0xFFD060FFu,25);
    }
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest PE mapped: base=%08x size=%08x entry=%08x; %zu imports bound; %u lifted functions",
        imageBase,imageSize,entry,imports.size(),recomp_dispatch_count);
}
uint32_t callGuest(uint32_t va, const std::vector<uint32_t>& args, uint32_t cleanup, bool threadStart) {
    State saved; saved.save();
    // Parallel guest threads: guest code runs without the machine; the runtime re-takes it on the
    // way back in (import/override trampolines). Restored to the same depth on return.
    const unsigned held=parallelGuest&&freeRunning?machine.releaseAll():0;
    try {
        recomp_func_t fn=recomp_lookup_manual(va);if(!fn)fn=recomp_lookup(va);
        if (!fn) fn=recomp_lookup_import(va);
        if (!fn) throw GuestStop("No guest function at " + hex(va));
        for (auto it=args.rbegin();it!=args.rend();++it) { g_esp-=4; write32(g_esp,*it); }
        g_esp-=4; write32(g_esp,RECOMP_RETADDR);
        fn(); g_esp+=cleanup;
        if (g_esp!=saved.esp&&!(threadStart&&g_esp+4u*uint32_t(args.size())==saved.esp)) throw GuestStop("Guest call stack imbalance at " + hex(va));
        uint32_t result=g_eax; machine.reacquire(held); saved.load(); return result;
    } catch (...) { machine.reacquire(held); saved.load(); throw; }
}
#include "guest_modules.inc"
void testLiftedCopy() {
    uint32_t source=allocate(128), dest=allocate(128);
    for (unsigned i=0;i<128;++i) static_cast<unsigned char*>(ptr(source,128))[i]=static_cast<unsigned char>(i^0xa5);
    g_esi=0x11111111; g_edi=0x22222222; g_xmm[7].u64[0]=0xfedcba9876543210ull;
    auto stack=g_esp;
    for (uint32_t length : {0u,1u,3u,4u,7u,63u,127u}) {
        std::memset(ptr(dest,128),0xcc,128);
        auto result=callGuest(0x401000,{dest,source,length},12);
        if (result!=length || std::memcmp(ptr(dest,length),ptr(source,length),length) ||
            static_cast<unsigned char*>(ptr(dest,128))[length]!=0xcc || g_esp!=stack ||
            g_esi!=0x11111111 || g_edi!=0x22222222 || g_xmm[7].u64[0]!=0xfedcba9876543210ull)
            throw GuestStop("Lifted copy/callback state validation failed");
    }
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Real lifted sub_00401000 passed 7 copy/cdecl stack cases on a 64-bit host");
}
void timerTestCallback(){timerTestCalls.push_back(arg(0));ret(0,5);}
void testGuestTimers(){
    auto imported=[&](const std::string& name){for(uint32_t i=0;i<imports.size();++i)if(imports[i].name==name)return importBase+i*16;throw GuestStop("Timer test import unavailable");};
    uint32_t set=imported("winmm.dll!timeSetEvent"),kill=imported("winmm.dll!timeKillEvent");
    auto wait=[&](unsigned count){auto until=std::chrono::steady_clock::now()+std::chrono::seconds(2);while(timerTestCalls.size()<count){if(std::chrono::steady_clock::now()>until)throw GuestStop("Timer callback deadline failed");checkGuestProgress();yieldGuestMachine(1);}};
    timerTestActive=true;timerTestCalls.clear();
    try{
        auto first=callGuest(set,{2,0,timerTestAddress,0,0x100});if(!first)throw GuestStop("Timer creation failed");wait(1);
        if(timerTestCalls[0]!=first||timerHandles.count(first))throw GuestStop("One-shot timer retirement failed");
        auto worker=timerWorker->id;
        auto periodic=callGuest(set,{2,0,timerTestAddress,0,0x101});wait(3);
        if(callGuest(kill,{periodic})||timerHandles.count(periodic))throw GuestStop("Periodic timer cancellation failed");
        size_t after=timerTestCalls.size();auto cancelled=callGuest(set,{20,0,timerTestAddress,0,0x100});
        if(callGuest(kill,{cancelled}))throw GuestStop("Pending timer cancellation failed");
        auto until=std::chrono::steady_clock::now()+std::chrono::milliseconds(25);while(std::chrono::steady_clock::now()<until){checkGuestProgress();yieldGuestMachine(1);}
        if(timerTestCalls.size()!=after||!timerHandles.empty()||timerWorker->id!=worker||guestThreads.size()!=1)throw GuestStop("Timer cancellation/worker reuse failed");
        timerTestActive=false;
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Timer worker passed: one-shot, periodic, synchronous cancel, pending cancel, retirement and single-thread reuse");
    }catch(...){timerTestActive=false;for(auto& timer:timerHandles)timer.second->cancelled=true;timerHandles.clear();throw;}
}
void testGuestFileTime(){
    auto imported=[&](const std::string& name){for(uint32_t i=0;i<imports.size();++i)if(imports[i].name==name)return importBase+i*16;throw GuestStop("File-time import unavailable");};
    uint32_t local=imported("kernel32.dll!FileTimeToLocalFileTime"),system=imported("kernel32.dll!FileTimeToSystemTime");
    uint32_t data=allocate(48);uint64_t epoch=116444736000000000ull+1234ull*10000ull;
    std::memset(ptr(data,48),0xa5,48);std::memcpy(ptr(data,8),&epoch,8);
    bool okay=callGuest(local,{data,data+8})==1&&read32(data+8)==uint32_t(epoch)&&read32(data+12)==uint32_t(epoch>>32)
        &&callGuest(system,{data+8,data+16})==1;
    const uint16_t expected[]={1970,1,4,1,0,0,1,234};
    okay=okay&&!std::memcmp(ptr(data+16,16),expected,16)&&read32(data+32)==0xa5a5a5a5u;
    okay=okay&&callGuest(local,{data,data})==0;
    uint64_t invalid=0x8000000000000000ull;std::memcpy(ptr(data,8),&invalid,8);
    okay=okay&&callGuest(system,{data,data+16})==0;
    heaps->free(GuestHeaps::process,data);
    if(!okay)throw GuestStop("Guest file-time conversion self-check failed");
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest UTC FILETIME conversions passed: epoch, milliseconds, guards and invalid input");
}
void testGuestCriticalSections(){
    auto imported=[&](const std::string& name){for(uint32_t i=0;i<imports.size();++i)if(imports[i].name=="kernel32.dll!"+name)return importBase+i*16;throw GuestStop("Critical-section import unavailable");};
    uint32_t initialize=imported("InitializeCriticalSection"),enter=imported("EnterCriticalSection"),leave=imported("LeaveCriticalSection"),remove=imported("DeleteCriticalSection");
    uint32_t data=allocate(32);std::memset(ptr(data,32),0xa5,32);
    callGuest(initialize,{data});callGuest(enter,{data});callGuest(enter,{data});
    bool okay=read32(data+8)==2&&read32(data+12)==guestThreadId&&read32(data+24)==0xa5a5a5a5u;
    callGuest(remove,{data});okay=okay&&criticalSections.count(data)&&pendingCriticalDeletes.count(data);
    callGuest(leave,{data});okay=okay&&read32(data+8)==1&&criticalSections.count(data);
    callGuest(leave,{data});okay=okay&&!criticalSections.count(data)&&!pendingCriticalDeletes.count(data)&&read32(data+8)==0;
    callGuest(initialize,{data});callGuest(remove,{data});okay=okay&&!criticalSections.count(data);
    heaps->free(GuestHeaps::process,data);

    // Deadlock cycle resolution test: Thread 1 holds csA and requests csB; Worker 9001 holds csB and requests csA.
    uint32_t csA=allocate(32),csB=allocate(32);
    callGuest(initialize,{csA});callGuest(initialize,{csB});
    callGuest(enter,{csA});
    std::atomic<bool> workerHoldsB{false},workerDone{false};
    std::thread deadlockWorker([&]{
        std::unique_lock<MachineMutex> lease(machine);machineLease=&lease;guestThreadId=9001;
        uint32_t workerStack=allocate(64*1024);
        State fresh;fresh.esp=workerStack+64*1024-64;fresh.load();
        callGuest(enter,{csB});
        workerHoldsB=true;
        notifyGuestSync();
        callGuest(enter,{csA});
        callGuest(leave,{csA});
        callGuest(leave,{csB});
        heaps->free(GuestHeaps::process,workerStack);
        forgetThreadTrace();
        workerDone=true;
        notifyGuestSync();
        machineLease=nullptr;
    });
    while(!workerHoldsB.load()){checkGuestProgress();waitGuestSync(guestSyncGeneration.load(),5);}
    while(true){
        {
            std::lock_guard<std::mutex> lock(threadTracesMutex);
            auto it=threadTraces.find(9001);
            if(it!=threadTraces.end()&&it->second){
                const char* w=it->second->wait.load();
                if(w&&!std::strcmp(w,"EnterCriticalSection")&&it->second->handle.load()==csA)break;
            }
        }
        checkGuestProgress();waitGuestSync(guestSyncGeneration.load(),5);
    }
    callGuest(enter,{csB});
    bool deadlockPassed=read32(csA+12)==guestThreadId&&read32(csB+12)==guestThreadId;
    callGuest(leave,{csB});
    callGuest(leave,{csA});
    machineLease->unlock();
    deadlockWorker.join();
    machineLease->lock();
    callGuest(remove,{csA});callGuest(remove,{csB});
    heaps->free(GuestHeaps::process,csA);heaps->free(GuestHeaps::process,csB);
    okay=okay&&deadlockPassed&&workerDone.load();

    if(!okay)throw GuestStop("Guest critical-section retirement self-check failed");
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest critical sections passed recursion, owner, guards, deferred retirement, reinitialization and deadlock resolution");
}
thread_local uint32_t dynamicThunkAddress{};
void generatedTestCallback(){++generatedTestCalls;ret(read32(arg(0)),0);}
void dynamicThunk(){
    uint32_t start=dynamicThunkAddress,pc=start;
    // (parallel guest threads: the lookup already checked the address is committed, see recomp_lookup_manual)
    if((!parallelGuest&&!memory->readable(start,5))||read32(start)!=0x24748b56u||*static_cast<uint8_t*>(ptr(start+4,1))!=8)
        throw GuestStop("Invalid generated callback at "+hex(start));
    uint32_t originalEsi=g_esi,esi=0,eax=g_eax,ecx=g_ecx,originalEsp=g_esp;
    unsigned saved=0,arguments=0,totalArguments=0;bool pending=false,stackCleared=false,popped=false,compared=false;int comparison=0;
    // Direct calls (NFSU2_THUNK_FAST, default on): the sound mixer runs these chains hundreds of times a
    // frame, and callGuest per target (a std::vector of arguments, a full CPU-state save/restore, three
    // lookups and a machine release/re-acquire) cost more than the targets. A generated chain is plain
    // cdecl x86 (push esi; call; add esp), so it calls the lifted target the way the x86 call would: esi
    // pushed, return address, callee pops nothing. The machine is released once for the whole chain (callGuest
    // released it around every call; the interpreter between calls only touches guest memory). Targets with
    // a runtime override (or the self-tests) still go through callGuest.
    static const bool fastCalls=[]{const char* e=std::getenv("NFSU2_THUNK_FAST");return !e||std::atoi(e)!=0;}();
    const unsigned held=fastCalls&&parallelGuest&&freeRunning?machine.releaseAll():0;
    struct Reacquire{unsigned depth;~Reacquire(){machine.reacquire(depth);}} reacquireOnExit{held};
    struct TargetSlot{uint32_t va;recomp_func_t fn;};
    static thread_local TargetSlot targets[256];
    auto callTarget=[&](uint32_t target)->uint32_t{
        if(generatedTestActive&&target==generatedTestTarget)return callGuest(target,{esi},4);
        // The lookup also validates the target (the chain may only call lifted code), once per target.
        TargetSlot& slot=targets[(target>>2)&255];
        if(slot.va!=target){
            const recomp_func_t lifted=recomp_lookup(target);
            if(!lifted)throw GuestStop("Generated callback calls unlifted "+hex(target));
            slot.va=target;slot.fn=nfs_override_lookup(target)?nullptr:lifted;
        }
        if(!fastCalls||generatedTestActive||timerTestActive||!slot.fn)return callGuest(target,{esi},4);
        const uint32_t sp=g_esp,cur=g_cur_func;
        g_eax=eax;g_ecx=ecx;g_esi=esi;
        g_esp=sp-4;write32(g_esp,esi);g_esp-=4;write32(g_esp,RECOMP_RETADDR);
        slot.fn();g_esp+=4;g_cur_func=cur;
        if(g_esp!=sp)throw GuestStop("Guest call stack imbalance at "+hex(target));
        g_esi=originalEsi;
        return g_eax;
    };
    auto byte=[&](){return *static_cast<const uint8_t*>(ptr(pc++,1));};
    auto word=[&](){uint32_t value=read32(pc);pc+=4;return value;};
    for(unsigned steps=0;steps<4096&&pc-start<65536;++steps){
        uint32_t instruction=pc;uint8_t op=byte();
        if(op==0x56){if(!saved){saved=1;}else{++arguments;++totalArguments;pending=true;stackCleared=false;}continue;}
        if(op==0xe8&&pending){int32_t delta=static_cast<int32_t>(word());uint32_t target=pc+delta;
            eax=callTarget(target);pending=false;continue;}
        if(op==0x83){uint8_t form=byte(),delta=byte();
            if(form==0xc6){esi+=int8_t(delta);compared=false;continue;}
            if(form==0xc4&&uint32_t(int32_t(int8_t(delta)))==arguments*4&&!pending){stackCleared=true;arguments=0;compared=false;continue;}
        }
        if(op==0x81){uint8_t form=byte();uint32_t delta=word();
            if(form==0xc6){esi+=delta;compared=false;continue;}
            if(form==0xc4&&delta==arguments*4&&!pending){stackCleared=true;arguments=0;compared=false;continue;}
        }
        if(op==0x89){uint8_t form=byte();uint32_t offset;
            if(form==0x86)offset=word();else if(form==0x46)offset=byte();else throw GuestStop("Generated callback store form pending");
            write32(esi+offset,eax);continue;}
        if(op==0x8b){uint8_t form=byte();
            if(form==0x74||form==0xb4){uint8_t sib=byte();uint32_t offset=form==0x74?uint32_t(int32_t(int8_t(byte()))):word();
                if(sib==0x24&&saved&&offset==4*(saved+arguments)+4){esi=read32(originalEsp+4);continue;}}
            if(form==0x46){eax=read32(esi+byte());continue;}
            if(form==0x06){eax=read32(esi);continue;}
            if(form==0x4e){ecx=read32(esi+uint32_t(int32_t(int8_t(byte()))));continue;}
            if(form==0x8e){ecx=read32(esi+word());continue;}
            if(form==0x0e){ecx=read32(esi);continue;}
            if(form==0xc1){eax=ecx;continue;}
        }
        if(op==0x3b&&byte()==0xc1){comparison=int32_t(eax)<int32_t(ecx)?-1:int32_t(eax)>int32_t(ecx)?1:0;compared=true;continue;}
        if(op==0x0f&&byte()==0xaf){uint8_t form=byte();
            if(form==0x46){eax*=read32(esi+uint32_t(int32_t(int8_t(byte()))));compared=false;continue;}
            if(form==0x86){eax*=read32(esi+word());compared=false;continue;}
            if(form==0x06){eax*=read32(esi);compared=false;continue;}
        }
        if(op>=0x7c&&op<=0x7f&&compared){int8_t delta=int8_t(byte());bool taken=op==0x7c?comparison<0:op==0x7d?comparison>=0:op==0x7e?comparison<=0:comparison>0;
            if(taken){uint32_t target=pc+int32_t(delta);if(target<start||target-start>=65536)throw GuestStop("Generated callback branch outside budget");pc=target;}continue;}
        if(op==0xc6&&byte()==0x46&&byte()==0&&byte()==0){*static_cast<uint8_t*>(ptr(esi,1))=0;continue;}
        if(op==0x03||op==0x2b){uint8_t form=byte();uint32_t offset;
            if(form==0x46)offset=uint32_t(int32_t(int8_t(byte())));else if(form==0x86)offset=word();else if(form==0x06)offset=0;else throw GuestStop("Generated callback arithmetic form pending");
            if(op==0x03)eax+=read32(esi+offset);else eax-=read32(esi+offset);compared=false;continue;}
        if(op==0x5e&&stackCleared&&!pending){popped=true;continue;}
        if(op==0xc3&&popped&&saved&&totalArguments>0&&!arguments){g_eax=eax;g_ecx=ecx;g_esi=originalEsi;g_esp=originalEsp+4;
            static unsigned completed=0;if(++completed<=3)NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Generated x86 callback translated: %08x, %u operations",start,steps+1);
            return;}
        uint32_t fault=instruction;
        if(memory->readable(fault,32)){
            const auto* raw=static_cast<const uint8_t*>(ptr(fault,32));std::ostringstream dump;
            for(unsigned i=0;i<32;++i)dump<<std::hex<<std::setw(2)<<std::setfill('0')<<unsigned(raw[i]);
            NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","Generated callback start=%08x offset=%03x bytes=%s",start,fault-start,dump.str().c_str());
        }
        throw GuestStop("Generated callback opcode pending at "+hex(fault));
    }
    NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","Generated callback budget reached start=%08x pc=%08x arguments=%u",start,pc,arguments);
    throw GuestStop("Generated callback did not return at "+hex(start));
}
void testGeneratedCallbacks(){
    uint32_t code=allocate(2048),data=allocate(840);std::vector<uint8_t> bytes;
    auto emit=[&](std::initializer_list<uint8_t> values){bytes.insert(bytes.end(),values.begin(),values.end());};
    auto word=[&](uint32_t value){for(unsigned i=0;i<4;++i)bytes.push_back(uint8_t(value>>(i*8)));};
    emit({0x56,0x8b,0x74,0x24,0x08});
    for(unsigned i=0;i<100;++i){emit({0x56,0xe8});word(generatedTestTarget-(code+uint32_t(bytes.size())+4));emit({0x89,0x46,0x04,0x83,0xc6,0x08});}
    emit({0x8b,0xb4,0x24});word(408);emit({0x81,0xc6});word(804);
    emit({0x8b,0x06,0x8b,0x4e,0x04,0x3b,0xc1,0x7f,0x02,0x8b,0xc1,0x0f,0xaf,0x46,0x04,0x89,0x46,0x14,
        0x03,0x46,0x04,0x89,0x46,0x18,0x2b,0x46,0x04,0x89,0x46,0x1c,0x81,0xc4});word(400);emit({0x5e,0xc3});
    std::memcpy(ptr(code,bytes.size()),bytes.data(),bytes.size());std::memset(ptr(data,840),0xa5,840);
    generatedTestActive=true;generatedTestCalls=0;
    try{
        for(auto values:{std::array<int32_t,2>{-4,5},std::array<int32_t,2>{-2,-5},std::array<int32_t,2>{INT32_MAX,2}}){
            write32(data+804,uint32_t(values[0]));write32(data+808,uint32_t(values[1]));
            uint32_t expected=uint32_t(std::max(values[0],values[1]))*uint32_t(values[1]);
            if(callGuest(code,{data},4)!=expected||read32(data+824)!=expected||read32(data+828)!=expected+uint32_t(values[1])||read32(data+832)!=expected||read32(data+836)!=0xa5a5a5a5u)
                throw GuestStop("Generated callback long routine/signed clamp failed");
        }
        if(generatedTestCalls!=300)throw GuestStop("Generated callback call count failed");
    }catch(...){generatedTestActive=false;heaps->free(GuestHeaps::process,code);heaps->free(GuestHeaps::process,data);throw;}
    generatedTestActive=false;heaps->free(GuestHeaps::process,code);heaps->free(GuestHeaps::process,data);
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Generated callbacks passed 300 calls, long context reload, signed clamps, 32-bit multiply/add/subtract, stack cleanup and guards");
}
} // namespace
// QueryPerformanceCounter for native code (src/runtime/native_math.c: sub_0043BE50), with the busy-wait
// detection of the import.
extern "C" uint64_t nfsQpcNow(){return qpcRead();}

#ifdef FO2_D3DX_LIFTED
extern "C" const recomp_dispatch_entry_t d3dx_recomp_dispatch_table[];
extern "C" const uint32_t d3dx_recomp_dispatch_count;
#endif
// The game's calls into the d3dx9 effect interface (ID3DXEffect: the 79 methods of its vtable in d3dx9_30.dll,
// md5 e4158626). The game reaches these methods only through the vtable, so their dispatch entries are wrapped (no
// lift change) when either switch is on:
// FO2_FX_STATS=1 (diagnostics): per frame, count, inclusive time, how many Set* calls pass the value the parameter
//   already holds, and the device calls made inside Begin, BeginPass, EndPass and End. [FO2 FX] every 300 frames.
// FO2_FX_CACHE (pass cache): BeginPass runs d3dx's state engine for every pass (~16 us each on the R36S, ~109 a race
//   frame). What a pass sends to the device depends on the effect, its technique and pass, the Begin flags and the
//   parameter values the game set through the Set* methods, which the wrappers follow. The device calls of a real
//   BeginPass are captured (nfsCapBegin) and kept per key; later BeginPasses with the same key replay them and make
//   only the changes to the effect object that EndPass and End rely on (emulateBeginPass). A pass that makes a
//   synchronous call is never replayed. Every 32nd use of an entry runs the real BeginPass and compares; a difference
//   retires the key for good. 1 or unset = cache, 2 = check only (always the real BeginPass, compared with the
//   last recording of its key), 0 = off. R36S, 3+3 autosteer races: 97% of passes replayed, none different, ~0.5 ms
//   less game thread per frame at equal draws. [FO2 FXCACHE] every 300 frames.
namespace fxstats {
constexpr int N=79;
constexpr uint32_t kVa[N]={0xafaa44,0xafaa2d,0xafb28e,0xafbbeb,0xaff164,0xafbc36,0xafe4c5,0xb0a1de,0xafe741,0xafe7cd,
    0xafe7eb,0xafd2d1,0xafb74e,0xafb77c,0xafb824,0xafb85b,0xb05250,0xb05250,0xafc324,0xafe22d,0xb082ed,0xb083a5,0xb06508,
    0xaffbf4,0xb06637,0xaffc8b,0xb06357,0xaff9fd,0xb069b9,0xafff6f,0xb070fd,0xb004e6,0xb06d3d,0xb0023e,0xb05d75,0xaff8a5,
    0xb05715,0xaff772,0xb05bee,0xb032b7,0xb058d2,0xb03127,0xb05999,0xb0318b,0xb05cad,0xb03304,0xb05a60,0xb031ef,0xb05b27,
    0xb03253,0xb05fff,0xb03351,0xb060ba,0xb033ee,0xb061bd,0xb0628a,0xaff713,0xafbb83,0xb0056c,0xb005b4,0xb0b669,0xb0b547,
    0xafc38a,0xb07bfa,0xb09a4d,0xb098db,0xaff485,0xaff30c,0xafbbb7,0xafb905,0xb0525a,0xb0a206,0xb0a222,0xb0b4f1,0xb0a24b,
    0xb09f3f,0xb0a736,0xafe99a,0xb05680};
const char* const kName[N]={"QueryInterface","AddRef","Release","GetDesc","GetParameterDesc","GetTechniqueDesc","GetPassDesc",
    "GetFunctionDesc","GetParameter","GetParameterByName","GetParameterBySemantic","GetParameterElement","GetTechnique",
    "GetTechniqueByName","GetPass","GetPassByName","GetFunction","GetFunctionByName","GetAnnotation","GetAnnotationByName",
    "SetValue","GetValue","SetBool","GetBool","SetBoolArray","GetBoolArray","SetInt","GetInt","SetIntArray","GetIntArray",
    "SetFloat","GetFloat","SetFloatArray","GetFloatArray","SetVector","GetVector","SetVectorArray","GetVectorArray","SetMatrix",
    "GetMatrix","SetMatrixArray","GetMatrixArray","SetMatrixPointerArray","GetMatrixPointerArray","SetMatrixTranspose",
    "GetMatrixTranspose","SetMatrixTransposeArray","GetMatrixTransposeArray","SetMatrixTransposePointerArray",
    "GetMatrixTransposePointerArray","SetString","GetString","SetTexture","GetTexture","GetPixelShader","GetVertexShader",
    "SetArrayRange","GetPool","SetTechnique","GetCurrentTechnique","ValidateTechnique","FindNextValidTechnique",
    "IsParameterUsed","Begin","BeginPass","CommitChanges","EndPass","End","GetDevice","OnLostDevice","OnResetDevice",
    "SetStateManager","GetStateManager","BeginParameterBlock","EndParameterBlock","ApplyParameterBlock",
    "DeleteParameterBlock","CloneEffect","SetRawValue"};
constexpr int kBegin=63,kBeginPass=64,kEndPass=66,kEnd=67;
recomp_func_t orig[N];
std::atomic<uint64_t> calls[N],same[N],ticks[N];
std::mutex lastMutex;
std::unordered_map<uint64_t,std::vector<uint8_t>> last;   // (effect, handle) -> the value last set
bool enabled(){static const bool on=[]{const char* e=std::getenv("FO2_FX_STATS");return e&&e[0]=='1';}();return on;}
int cacheMode(){static const int m=[]{const char* e=std::getenv("FO2_FX_CACHE");return !e||!e[0]?1:(e[0]=='1'||e[0]=='2')?e[0]-'0':0;}();return m;}
inline uint64_t now(){
#if defined(__aarch64__)
    uint64_t v;asm volatile("mrs %0, cntvct_el0":"=r"(v));return v;
#else
    return uint64_t(std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now().time_since_epoch()).count());
#endif
}
inline double tickUs(){
#if defined(__aarch64__)
    static const double us=[]{uint64_t f;asm volatile("mrs %0, cntfrq_el0":"=r"(f));return 1e6/double(f);}();return us;
#else
    return 1e-3;
#endif
}
inline uint64_t mix64(uint64_t x){x^=x>>30;x*=0xBF58476D1CE4E5B9ull;x^=x>>27;x*=0x94D049BB133111EBull;return x^(x>>31);}
// The Set* value a call passes: where it is in guest memory and how many bytes (0: not compared)
void valueOf(int i,uint32_t esp,uint32_t& at,uint32_t& bytes){
    const uint32_t a2=esp+12;at=0;bytes=0;
    auto rd=[&](uint32_t va){return memory->readable(va,4)?read32(va):0u;};
    switch(i){
    case 22:case 26:case 30:case 52:at=a2;bytes=4;break;                          // SetBool, SetInt, SetFloat, SetTexture: by value
    case 34:at=rd(a2);bytes=16;break;                                             // SetVector
    case 38:case 44:at=rd(a2);bytes=64;break;                                     // SetMatrix, SetMatrixTranspose
    case 20:at=rd(a2);bytes=rd(esp+16);break;                                     // SetValue(h, p, bytes)
    case 24:case 28:case 32:at=rd(a2);bytes=rd(esp+16)*4;break;                   // Set{Bool,Int,Float}Array(h, p, n)
    case 36:at=rd(a2);bytes=rd(esp+16)*16;break;                                  // SetVectorArray
    case 40:case 46:at=rd(a2);bytes=rd(esp+16)*64;break;                          // SetMatrix{,Transpose}Array
    case 58:at=esp+8;bytes=4;break;                                               // SetTechnique(h)
    default:break;
    }
    if(bytes>4096||(bytes&&!memory->readable(at,bytes)))bytes=0;
}
// ---- device calls inside Begin / BeginPass / EndPass / End (FO2_FX_STATS) ----
int inside=-1;   // 0 Begin, 1 BeginPass, 2 EndPass, 3 End (game thread)
uint64_t devCalls[4][16*128],devSync[4],devTotal[4];
inline int slotOf(int i){return i==kBegin?0:i==kBeginPass?1:i==kEndPass?2:i==kEnd?3:-1;}
// ---- pass cache ----
struct EffectParams {std::unordered_map<uint32_t,uint64_t> term;uint64_t sum=0;};
std::unordered_map<uint32_t,EffectParams> params;   // effect -> its parameter values, as a sum of per-handle hashes
std::mutex paramsMutex;   // Set* calls may come from a loading thread
uint64_t nonce=0;
struct Key {uint32_t effect,tech,pass,flags;uint64_t values;bool operator==(const Key& o)const{return effect==o.effect&&tech==o.tech&&pass==o.pass&&flags==o.flags&&values==o.values;}};
struct KeyHash {size_t operator()(const Key& k)const{return size_t(mix64(k.values^(uint64_t(k.effect)<<32)^(uint64_t(k.tech)<<16)^k.pass^(uint64_t(k.flags)<<40)));}};
struct Entry {void* rec=nullptr;uint32_t uses=0;bool banned=false;};
std::unordered_map<Key,Entry,KeyHash> entries;
struct Stats {uint64_t calls,replayed,recorded,verified,mismatched,invalid,ineligible,banned,gone,partial,failed,other;} st{};
int mismatchLogs=0;
void noteSet(int i){
    const uint32_t esp=g_esp,effect=read32(esp+4);
    std::lock_guard<std::mutex> l(paramsMutex);
    EffectParams& p=params[effect];
    uint32_t at,bytes;valueOf(i,esp,at,bytes);
    const bool known=bytes!=0&&i!=56;
    if(!known){p.sum+=mix64(++nonce^0x5A5A5A5A00000000ull);return;}   // a change the key cannot describe: a new key
    const uint32_t handle=i==58?0xFFFFFFFFu:read32(esp+8);
    const uint8_t* v=static_cast<const uint8_t*>(ptr(at,bytes));
    uint64_t h=mix64(uint64_t(handle)<<8^uint64_t(i)^uint64_t(bytes)<<40);
    for(uint32_t o=0;o<bytes;o+=8){uint64_t w=0;std::memcpy(&w,v+o,std::min<uint32_t>(8,bytes-o));h=mix64(h^w);}
    auto f=p.term.find(handle);
    if(f!=p.term.end()){p.sum-=f->second;f->second=h;}else p.term.emplace(handle,h);
    p.sum+=h;
}
inline bool changesParameters(int i){
    switch(i){case 20:case 22:case 24:case 26:case 28:case 30:case 32:case 34:case 36:case 38:case 40:case 42:case 44:case 46:
        case 48:case 50:case 52:case 56:case 58:case 69:case 70:case 71:case 75:case 78:return true;default:return false;}
}
// What d3dx9_30's BeginPass (0x509A4D) leaves in the effect object besides the device calls, for EndPass (0x4FF485),
// CommitChanges and End: the result, the current pass and its parameter list, the cleared dirty set, the shaders'
// in-use bits, the pass count and the state manager's current effect, the in-pass flag. The pass's stamp is left as
// it was: the next real BeginPass then re-evaluates at least what it would have (never less).
void emulateBeginPass(uint32_t e,uint32_t tech,uint32_t pass){
    write32(e+0x28,0);
    const uint32_t passPtr=read32(tech+0x3c)+pass*0x48;
    write32(e+0xd8,read32(tech+0x90)+read32(e+0xcc)*pass*4);
    if(const uint32_t n=read32(e+0xcc))std::memset(ptr(read32(e+0x124),n),0,n);
    write32(e+0x60,passPtr);
    if(const uint32_t s=read32(passPtr+8))write32(s+0xc,read32(s+0xc)|1);
    if(const uint32_t s=read32(passPtr+0xc))write32(s+0xc,read32(s+0xc)|1);
    const uint32_t count=read32(e+0x40);write32(count,read32(count)+1);
    if(const uint32_t m=read32(e+0x54))write32(m+0xc,e);
    write32(e+0x134,read32(e+0x134)|0x40);
}
}  // namespace fxstats
extern "C" void nfsCapBegin();
extern "C" int nfsCapEnd();
extern "C" void* nfsPassRecTake();
extern "C" uint64_t nfsPassRecSig(const void*);
extern "C" uint32_t nfsPassRecCount(const void*);
extern "C" int nfsPassRecReplay(void*);
extern "C" void nfsPassRecFree(void*);
extern "C" void nfsPassRecDiff(const void*,const void*,char*,size_t);
// The device-call hook (nfs_fx_cap_depth set): count by kind and method while inside an effect method.
extern "C" void nfs_fx_capture(uint32_t token,const uint32_t*,uint32_t,int deferred){
    using namespace fxstats;
    if(inside<0)return;
    const uint32_t kind=(token-0x7e000000u)/4096,method=((token-0x7e000000u)%4096)/16;
    if(kind<16&&method<128)++devCalls[inside][kind*128+method];
    ++devTotal[inside];if(!deferred)++devSync[inside];
}
namespace fxstats {
void beginPass(){
    const uint32_t esp=g_esp,e=read32(esp+4),pass=read32(esp+8);
    if(!nfsIsGameThread()){++st.other;orig[kBeginPass]();return;}
    ++st.calls;
    const uint32_t flags=read32(e+0x134),mode=read32(e+0x58);
    uint16_t techIndex;std::memcpy(&techIndex,ptr(e+0x5e,2),2);
    const uint32_t tech=read32(e+0xc4)+techIndex*0xc4u;
    // Begun normally, not inside a pass, no pending debug message, a valid pass, no stamp wrap-around due
    if(mode!=4||(flags&0x41)||pass>=read32(tech+0x38)||read32(read32(e+0x38))>=0x80000000u){++st.ineligible;orig[kBeginPass]();return;}
    uint64_t values;{std::lock_guard<std::mutex> l(paramsMutex);values=params[e].sum;}
    const Key k{e,techIndex,pass,flags&0x38u,values};
    auto it=entries.find(k);
    Entry* en=it==entries.end()?nullptr:&it->second;
    if(en&&en->banned){++st.banned;orig[kBeginPass]();return;}
    if(en&&cacheMode()==1&&((++en->uses)&31)){
        const int r=nfsPassRecReplay(en->rec);
        if(r==1){emulateBeginPass(e,tech,pass);g_eax=0;g_esp+=12;++st.replayed;return;}
        ++(r==0?st.gone:st.partial);
        nfsPassRecFree(en->rec);entries.erase(it);en=nullptr;
    }
    nfsCapBegin();orig[kBeginPass]();const int n=nfsCapEnd();
    if(g_eax!=0){++st.failed;return;}
    void* rec=n<0?nullptr:nfsPassRecTake();
    if(!rec){
        ++st.invalid;
        if(cacheMode()==1){if(en){nfsPassRecFree(en->rec);en->rec=nullptr;en->banned=true;}else entries.emplace(k,Entry{nullptr,0,true});}
        return;
    }
    if(!en){
        if(entries.size()>=8192){for(auto& x:entries)nfsPassRecFree(x.second.rec);entries.clear();}
        entries.emplace(k,Entry{rec,0,false});++st.recorded;return;
    }
    if(nfsPassRecSig(rec)==nfsPassRecSig(en->rec)){++st.verified;nfsPassRecFree(rec);return;}
    ++st.mismatched;
    if(mismatchLogs<24){
        ++mismatchLogs;char buf[256];nfsPassRecDiff(en->rec,rec,buf,sizeof buf);
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"FO2","[FO2 FXCACHE] effect %08x technique %u pass %u differs from its recording: %s",e,techIndex,pass,buf);
    }
    if(cacheMode()==1){nfsPassRecFree(en->rec);en->rec=nullptr;en->banned=true;nfsPassRecFree(rec);}
    else{nfsPassRecFree(en->rec);en->rec=rec;}
}
template<int I> inline void run(){
    if constexpr(I==kBeginPass){if(cacheMode()){beginPass();return;}}
    orig[I]();
}
template<int I> void wrap(){
    if(changesParameters(I)&&cacheMode())noteSet(I);
    if(!enabled()){run<I>();return;}
    const uint32_t esp=g_esp;
    uint32_t at,bytes;valueOf(I,esp,at,bytes);
    if(bytes){
        const uint64_t key=(uint64_t(read32(esp+4))<<32)|(I==58?0u:read32(esp+8));
        const uint8_t* p=static_cast<const uint8_t*>(ptr(at,bytes));
        std::lock_guard<std::mutex> l(lastMutex);
        auto& v=last[key^(uint64_t(I)<<56)];
        if(v.size()==bytes&&!std::memcmp(v.data(),p,bytes))same[I].fetch_add(1,std::memory_order_relaxed);
        else v.assign(p,p+bytes);
    }
    const int slot=slotOf(I);const bool count=slot>=0&&nfsIsGameThread();
    const int outer=inside;
    if(count){inside=slot;++nfs_fx_cap_depth;}
    const uint64_t t0=now();
    run<I>();
    ticks[I].fetch_add(now()-t0,std::memory_order_relaxed);
    if(count){inside=outer;--nfs_fx_cap_depth;}
    calls[I].fetch_add(1,std::memory_order_relaxed);
}
template<int... I> constexpr std::array<recomp_func_t,N> wrappers(std::integer_sequence<int,I...>){return {{&wrap<I>...}};}
const std::array<recomp_func_t,N> kWrap=wrappers(std::make_integer_sequence<int,N>{});
}
extern "C" void fo2FxStatsFrame(){
    using namespace fxstats;
    if(!enabled()&&!cacheMode())return;
    static uint32_t frames=0;
    if(++frames%300)return;
    char buf[256];
    if(cacheMode()){
        const Stats s=st;st=Stats{};
        std::snprintf(buf,sizeof buf,"[FO2 FXCACHE] frame %u, per frame: %.1f BeginPass, %.1f replayed, %.1f recorded, %.1f same, %.2f different, "
            "%.1f not cacheable, %.1f retired, %.1f ineligible, %.2f gone, %.2f partial, %.2f other thread; %zu entries",
            frames,s.calls/300.0,s.replayed/300.0,s.recorded/300.0,s.verified/300.0,s.mismatched/300.0,s.invalid/300.0,s.banned/300.0,
            s.ineligible/300.0,s.gone/300.0,s.partial/300.0,s.other/300.0,entries.size());
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"FO2","%s",buf);
    }
    if(!enabled())return;
    struct Row{double us;double calls;double same;int i;};
    std::vector<Row> rows;double us=0,n=0;
    uint64_t methodCalls[4]={};
    for(int i=0;i<N;++i){
        const uint64_t c=calls[i].exchange(0),s=same[i].exchange(0),t=ticks[i].exchange(0);
        if(slotOf(i)>=0)methodCalls[slotOf(i)]=c;
        if(!c)continue;
        rows.push_back({t*tickUs()/300,c/300.0,c?100.0*s/c:0,i});us+=t*tickUs()/300;n+=c/300.0;
    }
    std::sort(rows.begin(),rows.end(),[](const Row& a,const Row& b){return a.us>b.us;});
    std::string line;
    std::snprintf(buf,sizeof buf,"[FO2 FX] frame %u: %.0f effect calls/frame, %.2f ms/frame inclusive:",frames,n,us/1000);line=buf;
    for(size_t k=0;k<rows.size()&&k<16;++k){
        std::snprintf(buf,sizeof buf," %s %.1f/f %.0f us%s",kName[rows[k].i],rows[k].calls,rows[k].us,"");line+=buf;
        if(rows[k].i==20||rows[k].i==22||rows[k].i==24||rows[k].i==26||rows[k].i==28||rows[k].i==30||rows[k].i==32||rows[k].i==34||
           rows[k].i==36||rows[k].i==38||rows[k].i==40||rows[k].i==44||rows[k].i==46||rows[k].i==52||rows[k].i==58){
            std::snprintf(buf,sizeof buf," (%.0f%% same)",rows[k].same);line+=buf;}
        line+=";";
    }
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"FO2","%s",line.c_str());
    // device calls per effect call, by kind/method (kind 2 = device)
    static const char* const slotName[4]={"Begin","BeginPass","EndPass","End"};
    for(int s=0;s<4;++s){
        if(!methodCalls[s]){std::memset(devCalls[s],0,sizeof devCalls[s]);devSync[s]=devTotal[s]=0;continue;}
        std::vector<std::pair<uint64_t,int>> top;
        for(int j=0;j<16*128;++j)if(devCalls[s][j])top.push_back({devCalls[s][j],j});
        std::sort(top.rbegin(),top.rend());
        std::snprintf(buf,sizeof buf,"[FO2 FX] inside %s: %.2f device calls each, %.3f synchronous:",slotName[s],
            double(devTotal[s])/methodCalls[s],double(devSync[s])/methodCalls[s]);line=buf;
        for(size_t k=0;k<top.size()&&k<14;++k){std::snprintf(buf,sizeof buf," k%d/m%d %.2f",top[k].second/128,top[k].second%128,double(top[k].first)/methodCalls[s]);line+=buf;}
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"FO2","%s",line.c_str());
        std::memset(devCalls[s],0,sizeof devCalls[s]);devSync[s]=devTotal[s]=0;
    }
}
namespace {
// Every indirect call and virtual method resolves its target here, so use an
// open-addressing table (built once, read-only afterwards) instead of a binary
// search over ~28k entries with a cache miss per step.
struct DispatchHash {
    static constexpr uint32_t slots=1u<<17;   // FlatOut2.exe + d3dx9_30.dll
    std::unique_ptr<uint32_t[]> keys{new uint32_t[slots]()};
    std::unique_ptr<recomp_func_t[]> funcs{new recomp_func_t[slots]()};
    static uint32_t slot(uint32_t va){return (va*0x9e3779b1u)>>15;}
    void add(const recomp_dispatch_entry_t* table,uint32_t count){
        for(uint32_t i=0;i<count;++i){
            uint32_t va=table[i].address,s=slot(va);
            if(va-0x7c000000u<0x04000000u)throw GuestStop("Lifted function overlaps reserved native dispatch stubs");
            while(keys[s])s=(s+1)&(slots-1);
            keys[s]=va;funcs[s]=table[i].func;
        }
    }
    DispatchHash(){
        static_assert(slots>2*(27742+1531),"dispatch hash load factor");
        add(recomp_dispatch_table,recomp_dispatch_count);
#ifdef FO2_D3DX_LIFTED
        add(d3dx_recomp_dispatch_table,d3dx_recomp_dispatch_count);
#endif
        uint32_t used=0;for(uint32_t i=0;i<slots;++i)used+=keys[i]!=0;
        if(used>slots/2)throw GuestStop("Dispatch hash over half full: "+std::to_string(used));
        if(fxstats::enabled()||fxstats::cacheMode()){   // FO2_FX_STATS, FO2_FX_CACHE: the effect methods' entries call through wrappers
            int wrapped=0;
            for(int i=0;i<fxstats::N;++i){
                if(i==17)continue;   // GetFunctionByName shares GetFunction's code (one entry)
                for(uint32_t s=slot(fxstats::kVa[i]);keys[s];s=(s+1)&(slots-1))
                    if(keys[s]==fxstats::kVa[i]){fxstats::orig[i]=funcs[s];funcs[s]=fxstats::kWrap[i];++wrapped;break;}
            }
            NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"FO2","[FO2 FX] %d of %d effect methods wrapped",wrapped,fxstats::N-1);
        }
    }
    recomp_func_t find(uint32_t va)const{
        if(!va)return nullptr;
        for(uint32_t s=slot(va);keys[s];s=(s+1)&(slots-1))if(keys[s]==va)return funcs[s];
        return nullptr;
    }
};
}
extern "C" recomp_func_t recomp_lookup(uint32_t va) {
    // Sound/input/D3D COM and import stubs resolve in recomp_lookup_import.
    // Avoid an always-failing hash probe on every native method call. The
    // table constructor checks that no lifted module occupies this range.
    if(va-0x7c000000u<0x04000000u)return nullptr;
    static const DispatchHash hash;
    return hash.find(va);
}
// Parallel guest threads: runtime functions reached from lifted code run under the machine. The lookup
// takes it and returns this trampoline, which runs the function and releases it (the lookup's side
// effects -- method tokens, dynamic thunk address -- stay protected until the function has used them).
thread_local recomp_func_t pendingRuntimeCall=nullptr;
void lockedRuntimeTrampoline(){
    recomp_func_t fn=pendingRuntimeCall;
    try{fn();}catch(...){machine.unlock();throw;}
    machine.unlock();
}
recomp_func_t lookupManualUnlocked(uint32_t va){
    if(timerTestActive&&va==timerTestAddress)return timerTestCallback;
    if(generatedTestActive&&va==generatedTestTarget)return generatedTestCallback;
    if(va>=GuestHeaps::firstArena&&va<GuestHeaps::firstArenaEnd&&memory&&memory->readable(va,5)&&read32(va)==0x24748b56u&&*static_cast<const uint8_t*>(ptr(va+4,1))==8){
        dynamicThunkAddress=va;return dynamicThunk;
    }
    return nfs_override_lookup(va);
}
extern "C" recomp_func_t recomp_lookup_manual(uint32_t va) {
    // Threads that take turns hold the machine already (taking it again would leave the handler's own
    // yields unable to release it): only free-running threads go through the trampoline.
    if(!parallelGuest||!freeRunning)return lookupManualUnlocked(va);
    // Cheap rejection first: most indirect calls are lifted functions or imports.
    const bool arena=va>=GuestHeaps::firstArena&&va<GuestHeaps::firstArenaEnd;
    if(arena&&!timerTestActive&&!generatedTestActive){
        // Generated callbacks in the guest heap: dynamicThunk interprets them and needs no machine (it
        // reads guest memory and calls lifted code). Only "is this page committed" reads the page map,
        // so remember per thread the 64 KB blocks already checked (heap arenas stay committed).
        static thread_local uint32_t checkedBlocks[64]={};
        const uint32_t block=(va>>16)|0x80000000u;uint32_t& slot=checkedBlocks[(va>>16)&63];
        if(slot!=block){
            machine.lock();bool ok;
            try{ok=memory&&memory->readable(va,5);}catch(...){machine.unlock();throw;}
            machine.unlock();
            if(!ok)return nullptr;
            slot=block;
        }
        if(read32(va)==0x24748b56u&&*static_cast<const uint8_t*>(ptr(va+4,1))==8){dynamicThunkAddress=va;return dynamicThunk;}
        return nullptr;
    }
    if(!arena&&!timerTestActive&&!generatedTestActive&&!nfs_override_lookup(va))return nullptr;
    machine.lock();
    recomp_func_t fn;
    try{fn=lookupManualUnlocked(va);}catch(...){machine.unlock();throw;}
    if(!fn){machine.unlock();return nullptr;}
    pendingRuntimeCall=fn;return lockedRuntimeTrampoline;
}
recomp_func_t lookupImportLocked(uint32_t va);
std::unordered_map<uint32_t,uint64_t> freeLockedCalls;
std::mutex freeLockedMutex;
std::string importName(uint32_t va);
extern "C" void nfsReportFreeLockedCalls(unsigned frames){
    std::vector<std::pair<uint64_t,uint32_t>> v;
    {std::lock_guard<std::mutex> l(freeLockedMutex);for(auto& e:freeLockedCalls)v.push_back({e.second,e.first});freeLockedCalls.clear();}
    std::sort(v.rbegin(),v.rend());
    std::string line="[NFSU2 WAIT] sound thread runtime calls needing the machine (per frame):";
    char buf[96];for(size_t i=0;i<v.size()&&i<10;++i){std::snprintf(buf,sizeof buf," %s=%.1f",importName(v[i].second).c_str(),double(v[i].first)/frames);line+=buf;}
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","%s",line.c_str());
}
std::string importName(uint32_t va){
    if(va>=importBase&&!((va-importBase)%16)){uint32_t i=(va-importBase)/16;if(i<imports.size())return imports[i].name;}
    char b[32];std::snprintf(b,sizeof b,"%08x",va);return b;
}
extern "C" recomp_func_t recomp_lookup_import(uint32_t va) {
    if(!parallelGuest||!freeRunning)return lookupImportLocked(va);
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
    // D3D9: queued calls need no machine; d3dDispatch takes it only for synchronous calls.
    if(va>=0x7e001000u&&va<0x7e010000u&&!(va%16)){d3dToken=va;return d3dDispatch;}
#endif
    // DirectSound buffer methods (GetStatus, GetCurrentPosition, Lock, Unlock, ...): soundStateMutex, no machine.
    // QueryInterface/AddRef/Release and the DirectSound object itself allocate guest memory: machine.
    if(va>=soundMethodBase+0x2000&&va<soundMethodBase+0x3000&&!(va%16)&&((va-soundMethodBase-0x2000)/16)>2){soundToken=va;return soundDispatch;}
    if(va>=importBase&&!((va-importBase)%16)){
        uint32_t index=(va-importBase)/16;
        if(index<imports.size()&&imports[index].freeFunction){lastImport=va;return imports[index].freeFunction;}
        if(index<imports.size()&&imports[index].lockFree){lastImport=va;++imports[index].calls;return imports[index].function;}
    }
    machine.lock();
    {std::lock_guard<std::mutex> l(freeLockedMutex);++freeLockedCalls[va];}  // diagnostics: which runtime calls make free threads take the machine
    recomp_func_t fn;
    try{fn=lookupImportLocked(va);}catch(...){machine.unlock();throw;}
    if(!fn){machine.unlock();return nullptr;}
    pendingRuntimeCall=fn;return lockedRuntimeTrampoline;
}
recomp_func_t lookupImportLocked(uint32_t va) {
    checkGuestProgress();
    if(va>=soundMethodBase+0x1000&&va<soundMethodBase+0x3000&&!(va%16)){soundToken=va;return soundDispatch;}
    if(va>=inputMethodBase+0x1000&&va<inputMethodBase+0x5000&&!(va%16)){inputToken=va;return inputDispatch;}  // kinds 1-4: DirectInput, keyboard, mouse, gamepad
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
    if(va>=0x7e001000u&&va<0x7e010000u&&!(va%16)){d3dToken=va;return d3dDispatch;}
#endif
    if (va<importBase || (va-importBase)%16) return nullptr;
    uint32_t index=(va-importBase)/16;
    if (index>=imports.size()) return nullptr;
    lastImport=va;
    if(++imports[index].calls<=3)
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest import %s from %08x",imports[index].name.c_str(),g_cur_func);
    return imports[index].function;
}
extern "C" void recomp_unresolved(const char* kind,uint32_t va,uint32_t from) {
    if(from==NFS_VA(0x00725270)&&memory){   // the audio callback dispatcher
        uint32_t node=read32(0x8b446c);
        for(unsigned i=0;i<12&&node&&memory->readable(node,16);++i){
            NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","Audio callback node=%08x next=%08x prev=%08x function=%08x data=%08x",node,read32(node),read32(node+4),read32(node+8),read32(node+12));
            node=read32(node);
        }
        if(memory->readable(va,24)){
            auto bytes=static_cast<const uint8_t*>(ptr(va,24));
            NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","Unlifted callback bytes %08x: %02x %02x %02x %02x %02x %02x %02x %02x %02x %02x %02x %02x %02x %02x %02x %02x",va,
                bytes[0],bytes[1],bytes[2],bytes[3],bytes[4],bytes[5],bytes[6],bytes[7],bytes[8],bytes[9],bytes[10],bytes[11],bytes[12],bytes[13],bytes[14],bytes[15]);
            if(memory->readable(va,512))for(unsigned part=0;part<8;++part){
                std::ostringstream dump;for(unsigned i=part*64;i<(part+1)*64;++i)dump<<std::hex<<std::setw(2)<<std::setfill('0')<<unsigned(bytes[i]);
                NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","Unlifted callback %03x: %s",part*64,dump.str().c_str());
            }
        }
    }
    throw GuestStop(std::string(kind)+" unresolved "+hex(va)+" from "+hex(from));
}
extern "C" void recomp_unimpl(uint32_t va,const char* what) {
    throw GuestStop("Instruction unsupported at "+hex(va)+": "+what);
}
extern "C" void recomp_dump_trace(const char*) {}
std::array<AndroidRenderMode,6> guestRenderModes{};
bool firstGameResolution=true;
void configureAndroidResolutionModes(){
    guestRenderModes=androidRenderModes(displayWidth.load(),displayHeight.load(),renderWidth.load(),renderHeight.load());
    const uint32_t labels[]={0x78fa1c,0x78fa14,0x78fa08,0x78f9fc,0x78f9f0,0x78f9e4};
    const char* original[]={"640x480","800x600","1024x768","1280x960","1280x1024","1600x1200"};
    for(unsigned i=0;i<6;++i){
        uint32_t capacity=i<2?8:12;
        if(std::strcmp(static_cast<const char*>(ptr(labels[i],capacity)),original[i]))throw GuestStop("Unexpected original resolution label");
        std::memset(ptr(labels[i],capacity),0,capacity);
        if(i<4)std::snprintf(static_cast<char*>(ptr(labels[i],capacity)),capacity,"%u%%",(i+1)*25);
        else std::snprintf(static_cast<char*>(ptr(labels[i],capacity)),capacity,"%ux%u",guestRenderModes[i].width,guestRenderModes[i].height);
        write32(0x800538+i*4,guestRenderModes[i].width);write32(0x800550+i*4,guestRenderModes[i].height);
    }
    write32(0x870d1c,5);
}
extern "C" int nfs_android_resolution(){
#if defined(NFS_R36S)
    return 0;
#else
    uint32_t width=renderWidth.load(),height=renderHeight.load();if(!width||!height)return 0;
    if(firstGameResolution){write32(0x870d1c,5);firstGameResolution=false;}
    uint32_t index=read32(0x870d1c);if(index>=guestRenderModes.size())throw GuestStop("Invalid Android resolution index");
    width=guestRenderModes[index].width;height=guestRenderModes[index].height;
    if(!memory->writable(arg(0),4)||!memory->writable(arg(1),4)){
        NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","nfs_android_resolution: non-writable outputs (arg0=0x%08x, arg1=0x%08x)",arg(0),arg(1));
        return 0;
    }
    const uint32_t w=arg(0),h=arg(1);
    write32(w,width);write32(h,height);ret(w,2);g_ecx=h;nfs_widescreen_set_resolution(width,height);
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest render resolution %ux%u slot=%u via original selector",width,height,index);
    return 1;
#endif
}

std::string connectGuestRuntime(const char* executable) {
    std::unique_lock<MachineMutex> guard(machine);machineLease=&guard;
    if (memory) return "Runtime guest ya inicializado";
    State original; original.save();
    try {
        stopRequested=false;
        // Interactive sessions (Android, R36S, Desktop) stop through player exit or signal cancellation.
        // Optional timeout can be enforced if NFSU2_BOOT_TIMEOUT is explicitly set in seconds (e.g. for CI/benchmarking).
        const char* timeoutEnv = std::getenv("NFSU2_BOOT_TIMEOUT");
        if (timeoutEnv && *timeoutEnv) {
            int seconds = std::atoi(timeoutEnv);
            bootDeadline = (seconds > 0) ? (std::chrono::steady_clock::now() + std::chrono::seconds(seconds))
                                         : std::chrono::steady_clock::time_point::max();
        } else {
            bootDeadline = std::chrono::steady_clock::time_point::max();
        }
        recomp_yield_hook=checkGuestProgress;
        memory=std::make_unique<GuestMemory>();
        hostGameRoot=std::string(executable); hostGameRoot=hostGameRoot.substr(0,hostGameRoot.find_last_of('/'));
        g_mem_base=reinterpret_cast<ptrdiff_t>(memory->base());
        testGuestHeaps(*memory);
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest heaps passed ownership, realloc preservation, zero tail, in-place failure and reuse checks");
        heaps=std::make_unique<GuestHeaps>(*memory);
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
        configureD3D9Bridge(memory->base(),allocate,freeD3DGuest);
#endif
        loadImage(executable);
        if(guestWidescreen){
            nfs_widescreen_init(hostGameRoot.c_str());
            NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Widescreen: %d HUD offsets loaded",nfs_widescreen_hud_entries());
        }else NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Widescreen disabled: original 4:3 geometry");
        // (NFSU2 rewrote its own resolution table here; FlatOut 2 reads its mode from device.cfg.)
        memory->commit(stackBase,stackSize); memory->commit(tib,0x1000);
        State fresh; fresh.esp=stackBase+stackSize-64; fresh.fs=tib; fresh.load();
        write32(tib,0xffffffff); write32(tib+4,stackBase+stackSize); write32(tib+8,stackBase); write32(tib+0x18,tib);
        initializeStaticTLS(tib);
        testStaticTLS(tib);
        // testLiftedCopy() calls SPEED2.EXE's memcpy at 0x401000; that address is other code in FlatOut2.exe.
        testGuestScheduling();
        testGuestInput();
        testGuestSoundCaps();
        // These call the guest's own imports by name: a test whose import FlatOut2.exe does not have is skipped.
        for (auto test : {testGuestTimers, testGuestFileTime, testGuestCriticalSections}) {
            try { test(); }
            catch (const GuestStop& stop) {
                if (std::string(stop.what()).find("import unavailable") == std::string::npos) throw;
                NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Self-test skipped: %s",stop.what());
            }
        }
        testGeneratedCallbacks();
#if 0   // NFSU2's GetRacingResolution self-test
        if(renderWidth.load()&&renderHeight.load()){
            uint32_t outputs=allocate(12);write32(outputs+8,0xdeadbeef);
            callGuest(NFS_VA(0x005BF2E0),{outputs,outputs+4});
            if(read32(outputs)!=renderWidth.load()||read32(outputs+4)!=renderHeight.load()||read32(outputs+8)!=0xdeadbeef)throw GuestStop("Guest resolution ABI failed");
            for(uint32_t i=0;i<6;++i){write32(0x870d1c,i);callGuest(NFS_VA(0x005BF2E0),{outputs,outputs+4});
                if(read32(outputs)!=guestRenderModes[i].width||read32(outputs+4)!=guestRenderModes[i].height||read32(outputs+8)!=0xdeadbeef)throw GuestStop("Guest resolution slot/guard check failed");}
            write32(0x870d1c,5);firstGameResolution=true;
            heaps->free(GuestHeaps::process,outputs);
            NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Guest resolution outputs, guard and stdcall stack passed");
        }
#endif
        fresh.load();
        bindGuestModuleImports();   // d3dx9_30.dll: mapped, DllMain run, the exe's IAT slots pointed at its exports
        // Restore a clean CPU state before executing the real CRT entry.
        fresh.load();
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Entering actual lifted CRT entry %08x",entry);
#if defined(NFS_PARALLEL_GUEST)
        {
            const char* e=std::getenv("NFSU2_PARALLEL_GUEST");
            if(!(e&&e[0]=='0')){
                // Imports that touch only the calling thread's state or a clock run without the machine.
                static const char* lockFree[]={"!GetLastError","!SetLastError","!TlsGetValue","!TlsSetValue","!GetCurrentThreadId",
                    "!GetTickCount","!timeGetTime","!QueryPerformanceCounter","!QueryPerformanceFrequency"};
                unsigned marked=0;
                for(auto& import:imports)for(const char* suffix:lockFree){
                    const size_t n=std::strlen(suffix);
                    if(import.name.size()>=n&&import.name.compare(import.name.size()-n,n,suffix)==0){import.lockFree=true;++marked;}
                }
                // Mutexes and Sleep: their own locking / no shared state (guest_threads.inc). Free threads only.
                for(auto& import:imports){
                    auto ends=[&](const char* suffix){const size_t n=std::strlen(suffix);return import.name.size()>=n&&import.name.compare(import.name.size()-n,n,suffix)==0;};
                    if(ends("!WaitForSingleObject"))import.freeFunction=waitSingleFree;
                    else if(ends("!ReleaseMutex"))import.freeFunction=releaseMutex;
                    else if(ends("!Sleep"))import.freeFunction=sleepShim;
                    else if(ends("!EnterCriticalSection"))import.freeFunction=enterCritical;
                    else if(ends("!LeaveCriticalSection"))import.freeFunction=leaveCritical;
                    if(import.freeFunction)++marked;
                }
                const char* list=std::getenv("NFSU2_PARALLEL_THREADS");std::string entries=list?list:NFS_SOUND_THREAD_ENTRY;
                for(size_t at=0;at<entries.size();){size_t end=entries.find_first_of(",; ",at);if(end==std::string::npos)end=entries.size();
                    if(end>at)freeThreadEntries.push_back(static_cast<uint32_t>(std::strtoul(entries.substr(at,end-at).c_str(),nullptr,16)));at=end+1;}
                parallelGuest=true;
                NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Parallel guest threads enabled (%u lock-free imports; NFSU2_PARALLEL_GUEST=0 disables)",marked);
            }
        }
#endif
        uint32_t result=callGuest(entry,{});
        joinGuestThreads(guard);machineLease=nullptr;shutdownGuestSound();
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
        shutdownD3D9Bridge();
#endif
        original.load();
        return "Entrada guest terminada: "+std::to_string(result);
    } catch (const std::exception& e) {
        NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","Guest integration boundary: %s",e.what());
        joinGuestThreads(guard);machineLease=nullptr;shutdownGuestSound();
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
        shutdownD3D9Bridge();
#endif
        original.load();
        return std::string("Arranque guest detenido: ")+e.what();
    }
}
void requestGuestRuntimeStop() {stopRequested=true;}
// Quitting (Select+Start, the window closing): wait until the game has no file open for writing (a save or
// profile being written), at most timeoutMs, then fsync whatever is open and sync the whole card. The guest
// is held at a runtime call while the handles are inspected (machine lock), so no write is half done; ending
// the process in the middle of a save, without a flush, is what left saves and card filesystems damaged.
void quiesceGuestFilesForExit(int timeoutMs){
    const auto deadline=std::chrono::steady_clock::now()+std::chrono::milliseconds(timeoutMs);
    int writable=-1;
    for(;;){
        {
            std::unique_lock<MachineMutex> lock(machine);
            writable=0;
            for(auto& entry:fileHandles){
                const int fl=::fcntl(entry.second,F_GETFL);
                if(fl>=0&&(fl&O_ACCMODE)!=O_RDONLY)++writable;
            }
            if(!writable||std::chrono::steady_clock::now()>=deadline){
                for(auto& entry:fileHandles)::fsync(entry.second);
                break;
            }
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(50));
    }
    ::sync();
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Exit: files flushed (%d still open for writing), card synced",writable);
}
void setGuestPaused(bool paused) {guestPaused=paused;}
bool guestDrivingControls() {return inputDrivingMode.load();}
extern "C" int nfsGuestDriving(){return inputDrivingMode.load()?1:0;}
// FO2_AUTOSTEER=1 (tests only): drives the player's car in races, so frame-rate tests see a car in the pack (overtakes,
// crashes, the camera on the track) instead of one held on the throttle against a wall. At each Present (game thread):
// the game object (0x8E8410), its player host (+0x9B8), the players (+0x14..+0x18); the player on this machine (type 1
// at +0x36C) and its car (+0x33C); a car's world matrix at +0x1B0 (rows: right, up, forward, position) and its velocity
// at +0x280 (FlatOut 2 1.2, nya-common-fo2's Car.h). It steers toward the nearest other car ahead (the AI cars follow
// the track), with the throttle (A) held, and presses reset (Y) after 3 s nearly stopped. The stick's X axis, A and Y
// reach the game through padItemValue (guest_input.inc). FO2_AUTOSTEER_GAIN (default 1.6, negative flips the side):
// stick per radian. [FO2 AUTOSTEER] lines every 300 frames.
extern "C" void fo2Autosteer(){
    static const bool on=[]{const char* e=std::getenv("FO2_AUTOSTEER");return e&&e[0]=='1';}();
    static const float gain=[]{const char* e=std::getenv("FO2_AUTOSTEER_GAIN");return e?float(std::atof(e)):1.6f;}();
    if(!on||!memory)return;
    const auto off=[]{autoSteerActive.store(false,std::memory_order_relaxed);};
    if(!fo2InRace()){off();return;}
    const auto rf=[](uint32_t va){uint32_t raw=read32(va);float v;std::memcpy(&v,&raw,4);return v;};
    const uint32_t game=read32(0x8E8410u);
    if(!game||!memory->readable(game+0x9B8,4)){off();return;}
    const uint32_t host=read32(game+0x9B8);
    if(!host||!memory->readable(host+0x14,8)){off();return;}
    const uint32_t first=read32(host+0x14),last=read32(host+0x18);
    if(last<=first||last-first>4*16||!memory->readable(first,last-first)){off();return;}
    uint32_t mine=0;uint32_t others[16];unsigned nOthers=0;
    for(uint32_t p=first;p<last;p+=4){
        const uint32_t pl=read32(p);
        if(!pl||!memory->readable(pl,0x6E0))continue;
        const uint32_t car=read32(pl+0x33C);
        if(!car||!memory->readable(car+0x1B0,0xE0))continue;
        if(read32(pl+0x36C)==1&&!mine)mine=car;else others[nOthers++]=car;
    }
    if(!mine){off();return;}
    float R[3],F[3],P[3],V[3];
    for(int k=0;k<3;++k){R[k]=rf(mine+0x1B0+4*k);F[k]=rf(mine+0x1D0+4*k);P[k]=rf(mine+0x1E0+4*k);V[k]=rf(mine+0x280+4*k);}
    float bestDist=200.f,along=0,side=0;bool found=false;
    for(unsigned i=0;i<nOthers;++i){
        float d[3];for(int k=0;k<3;++k)d[k]=rf(others[i]+0x1E0+4*k)-P[k];
        const float a=d[0]*F[0]+d[1]*F[1]+d[2]*F[2],sd=d[0]*R[0]+d[1]*R[1]+d[2]*R[2],dist=std::sqrt(d[0]*d[0]+d[1]*d[1]+d[2]*d[2]);
        if(a>4.f&&dist<bestDist){bestDist=dist;along=a;side=sd;found=true;}
    }
    const float angle=found?std::atan2(side,along):0.f;
    const float steer=std::max(-1.f,std::min(1.f,gain*angle));
    const float speed=std::sqrt(V[0]*V[0]+V[1]*V[1]+V[2]*V[2]);
    using clk=std::chrono::steady_clock;
    static clk::time_point stuckSince{},lastReset{},resetUntil{};static unsigned resets=0;
    const auto now=clk::now();
    if(speed>1.5f)stuckSince={};
    else if(stuckSince==clk::time_point{})stuckSince=now;
    else if(now-stuckSince>std::chrono::seconds(3)&&now-lastReset>std::chrono::seconds(5)){resetUntil=now+std::chrono::milliseconds(300);lastReset=now;stuckSince={};++resets;}
    autoSteerX.store(steer,std::memory_order_relaxed);
    autoSteerButtons.store(1u|(now<resetUntil?8u:0u),std::memory_order_relaxed);
    autoSteerActive.store(true,std::memory_order_relaxed);
    static unsigned n=0;
    if(n++%300==0){
        const float fv=speed>0.5f?(F[0]*V[0]+F[1]*V[1]+F[2]*V[2])/speed:0.f;
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","[FO2 AUTOSTEER] pos %.1f %.1f %.1f, forward %.2f %.2f %.2f, speed %.1f m/s (along forward %.2f); %u other cars, target %s %.1f m at %.0f deg, stick %.2f; resets %u",
            P[0],P[1],P[2],F[0],F[1],F[2],speed,fv,nOthers,found?"ahead":"none",bestDist,angle*57.2958f,steer,resets);
    }
}
// FO2_CPUID_EDX_OFF=<hex>: CPUID leaf 1 EDX bits the guest does not see (26 = SSE2: its video decoder then
// takes another IDCT path). g_cpuid_edx1 is the lifted code's mask (recomp_types.h, constant-initialized).
extern "C" uint32_t g_cpuid_edx1;
static const int cpuidMaskInit=[]{
    if(const char* e=std::getenv("FO2_CPUID_EDX_OFF"))g_cpuid_edx1&=~uint32_t(std::strtoul(e,nullptr,16));
    return 0;}();
// config/hooks.txt: 0x56C850 is FlatOut 2's physics step, which runs only while a race is on (not in the menus,
// nor in the race's pause menu). The pad's buttons mean different keys there (host/sdl_gamepad.h).
std::atomic<int64_t> lastRacePhysics{0};
// Physics steps since launch, for the [FO2 FRAMES] report (d3d9_gles/frame_stats.h): steps per frame shown.
static std::atomic<uint64_t> physicsStepsAll{0};
extern "C" uint64_t fo2PhysicsStepsTotal(){return physicsStepsAll.load(std::memory_order_relaxed);}
extern "C" int fo2_video_available(void);      // native/fo2_video.c
extern "C" void fo2_video_close(uint32_t player);
static uint32_t fo2ModeWidth=0,fo2ModeHeight=0;   // the adapter mode being filtered (recomp_hook, 0x5B06FA / 0x5B0716)
extern "C" { uint32_t g_recomp_skip_function=0; } // a skippable function returns at once after its hook (config/skippable.txt)
// A fourth chase camera, closer and higher than camera 1 of the same car (FO2_CAM4=0 disables). 0x524260 feeds Lua a
// script 512 bytes at a time; at 0x524276 eax is the count just read and esi the buffer. A car's camera.ini starts with
// "Cameras=" and has five cameras (the other camera files have another count); at its end this text is read as more of
// the file. Only the language itself is used: the game does not open every Lua library.
static void fo2CameraScriptRead(){
    static const bool on=[]{const char* e=std::getenv("FO2_CAM4");return !e||e[0]!='0';}();
    if(!on)return;
    static const char text[]=
        "\nlocal n=0 while Cameras[n+1] do n=n+1 end\n"
        "if n==5 then\n"
        "local a=Cameras[1] local p=a.PositionFrames[1].Offset local t=a.TargetFrames[1].Offset\n"
        "Cameras[6]=Cameras[5] Cameras[5]=Cameras[4]\n"
        "Cameras[4]={AnimationType=a.AnimationType,PositionType=a.PositionType,TargetType=a.TargetType,ZoomType=a.ZoomType,"
        "TrackerType=a.TrackerType,NearClipping=a.NearClipping,FarClipping=a.FarClipping,MinDisplayTime=a.MinDisplayTime,"
        "MaxDisplayTime=a.MaxDisplayTime,LodLevel=a.LodLevel,"
        "PositionFrames={[1]={Offset={p[1],p[2]+0.30,p[3]*0.96}}},"
        "TargetFrames={[1]={Offset={t[1],t[2]+0.35,t[3]}}},ZoomFrames=a.ZoomFrames,TrackerData=a.TrackerData}\n"
        "end\n";
    static uint32_t file=0;static size_t done=0;
    const uint32_t buffer=g_esi;
    if(g_eax>=8){if(std::memcmp(ptr(buffer,8),"Cameras=",8)==0){file=buffer;done=0;}return;}
    if(g_eax||buffer!=file)return;
    const size_t left=sizeof text-1-done,count=std::min<size_t>(left,0x200);
    if(!count){file=0;return;}
    std::memcpy(ptr(buffer,uint32_t(count)),text+done,count);
    done+=count;g_eax=uint32_t(count);
    static bool told=false;if(!told){told=true;std::printf("[FO2] camera 4 added to the cars' camera files\n");}
}
constexpr uint32_t openSpySelectPC = 4607880, openSpySelectZoom = 4607881;
constexpr char openSpyPC[] = "flatout2pc", openSpyZoom[] = "flatout2zp";
static_assert(sizeof openSpyPC == sizeof openSpyZoom);


// The game hashes its data at startup. Keep both of GameSpy's checksum
// representations when the menu recreates the instance to change catalogs.
static void fo2TransferOpenSpyChecksum(bool restore) {
    constexpr uint32_t digestSlot = 0x008D7800u, textSlot = 0x008D77FCu;
    static std::array<uint8_t, 20> digest{};
    static std::array<char, 41> text{};
    static bool saved = false;
    const uint32_t digestAddress = read32(digestSlot);
    const uint32_t textAddress = read32(textSlot);
    if (!digestAddress || !textAddress || (restore && !saved)) return;
    void* guestDigest = ptr(digestAddress, digest.size());
    void* guestText = ptr(textAddress, text.size());
    if (restore) {
        std::memcpy(guestDigest, digest.data(), digest.size());
        std::memcpy(guestText, text.data(), text.size());
    } else {
        std::memcpy(digest.data(), guestDigest, digest.size());
        std::memcpy(text.data(), guestText, text.size());
        saved = true;
    }
}

static void* fo2OpenSpyGameId() {
    // All the guest's GameSpy services share this game name.
    constexpr uint32_t address = 0x00677530u;
    if (imageSize < address - imageBase + sizeof openSpyPC) return nullptr;
    void* id = ptr(address, sizeof openSpyPC);
    if (std::memcmp(id, openSpyPC, sizeof openSpyPC) == 0 ||
        std::memcmp(id, openSpyZoom, sizeof openSpyZoom) == 0)
        return id;
    return nullptr;
}

// The port's own options, in the game's menus (FO2_PORT_OPTIONS=0 leaves them as they are): "Frame rate limit"
// (30 / 60 / 90 / 120) and "Render scale" (100 / 90 / 75 / 50 %) at the end of Game options and "Face buttons" (standard / swapped) in Controller options. The
// Lua added to OptionsMenu.bed (fo2OptionsMenuScript) reports a choice through GetPaletteColor (hook 0x4622DA) with
// a number no palette index reaches: 4607890 + 0/1 for the buttons, 4607900 + the limit for the frame rate,
// 4608000 + the percent for the render scale.
// The limit applies at once and is kept in frame_cap.txt next to the game (it then wins over the launcher's --cap);
// the buttons are swapped by the host (main.cpp, swap_buttons.txt, the same switch as Select + L1).
static bool fo2PortOptionsEnabled() {
    static const bool on = [] { const char* e = std::getenv("FO2_PORT_OPTIONS"); return !e || e[0] != '0'; }();
    return on;
}
constexpr uint32_t portSwapCode = 4607890u, portCapCode = 4607900u;
static constexpr unsigned kPortCaps[4] = {30, 60, 90, 120};
// Render scale (options menu): the screen's size and the scale this launch renders at (0: FO2_RENDER set, no entry).
// A choice is kept in render_scale.txt and applies at the next launch (host/main.cpp chooseResolution).
static uint32_t fo2NativeW = 0, fo2NativeH = 0;
static unsigned fo2ScalePct = 0;
static constexpr unsigned kPortScales[4] = {100, 90, 75, 50};
constexpr uint32_t portScaleCode = 4608000u;   // + percent
extern "C" void fo2SetNativeSize(uint32_t width, uint32_t height, unsigned percent) { fo2NativeW = width; fo2NativeH = height; fo2ScalePct = percent; }
static void (*fo2FaceSwapSet)(int) = nullptr;
static int (*fo2FaceSwapGet)() = nullptr;
extern "C" void fo2SetFaceSwapHandlers(void (*set)(int), int (*get)()) { fo2FaceSwapSet = set; fo2FaceSwapGet = get; }
// Menus on a screen that is not 4:3, with the widescreen on (options menu, "Menus"): stretched to the whole screen as
// before 2.4 (1, the default) or kept 4:3 with black bars (0). Races are not touched: their 3D is widened, their HUD
// goes to the edges. The 2D draws read it at once (d3d9_gles.cpp, decideWide); kept in menu_stretch.txt, or set with
// FO2_MENU_STRETCH=0/1 until a choice is made.
constexpr uint32_t portMenuCode = 4607895u;   // + 0 (4:3) / 1 (stretched)
static std::atomic<int> fo2MenuStretchState{-1};
extern "C" int fo2MenuStretch() {
    int v = fo2MenuStretchState.load(std::memory_order_relaxed);
    if (v >= 0) return v;
    v = 1;
    if (const char* e = std::getenv("FO2_MENU_STRETCH"); e && (e[0] == '0' || e[0] == '1')) v = e[0] - '0';
    if (FILE* f = std::fopen("menu_stretch.txt", "r")) { const int c = std::fgetc(f); std::fclose(f); if (c == '0' || c == '1') v = c - '0'; }
    fo2MenuStretchState.store(v, std::memory_order_relaxed);
    return v;
}
static bool fo2MenuEntryShown() {   // only where it changes something: widescreen on, a screen that is not 4:3
    const char* e = std::getenv("FO2_WIDESCREEN");
    return !(e && e[0] == '0') && fo2NativeW && fo2NativeH && fo2NativeW * 3 != fo2NativeH * 4;
}

static bool fo2PortSetting() {
    const uint32_t code = g_eax;
    if (code == portMenuCode || code == portMenuCode + 1) {
        fo2MenuStretchState.store(int(code - portMenuCode), std::memory_order_relaxed);
        if (FILE* f = std::fopen("menu_stretch.txt", "w")) { std::fprintf(f, "%u\n", code - portMenuCode); std::fclose(f); }
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO, "NFSU2", "[FO2] menus %s (options menu)", code == portMenuCode ? "4:3" : "stretched to the screen");
        g_eax = 34;
        return true;
    }
    if (code == portSwapCode || code == portSwapCode + 1) {
        if (fo2FaceSwapSet) fo2FaceSwapSet(int(code - portSwapCode));
        g_eax = 34;   // a valid palette index for the unused return value
        return true;
    }
    for (unsigned pct : kPortScales) {
        if (code != portScaleCode + pct) continue;
        if (FILE* f = std::fopen("render_scale.txt", "w")) { std::fprintf(f, "%u\n", pct); std::fclose(f); }
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO, "NFSU2", "[FO2] render scale %u%% from the next launch (options menu)", pct);
        g_eax = 34;
        return true;
    }
    for (unsigned fps : kPortCaps) {
        if (code != portCapCode + fps) continue;
        setGuestFrameLimit(fps);
        if (FILE* f = std::fopen("frame_cap.txt", "w")) { std::fprintf(f, "%u\n", fps); std::fclose(f); }
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO, "NFSU2", "[FO2] frame rate limit %u FPS (options menu)", fps);
        g_eax = 34;   // a valid palette index for the unused return value
        return true;
    }
    return false;
}

// Lua added at the end of OptionsMenu.bed: runs in that chunk, so it sees the file's locals (the option tables,
// TYPE_VALUE). The items have no Settings entry: their value lives here, set from the runtime's current state.
static std::string fo2OptionsMenuScript() {
    const unsigned cap = frameLimit.load(std::memory_order_relaxed);
    unsigned capIndex = 1;   // 60, also for "uncapped" and other values until the player picks one
    for (unsigned i = 0; i < 4; ++i) if (kPortCaps[i] == cap) capIndex = i;
    const int swap = fo2FaceSwapGet ? fo2FaceSwapGet() : 0;
    char head[512];
    int n = std::snprintf(head, sizeof head, "\nlocal portCap, portSwap, portMenus = %u, %d, %s\n", capIndex, swap ? 1 : 0,
                          fo2MenuEntryShown() ? (fo2MenuStretch() ? "0" : "1") : "nil");
    // render scale: the entry's values name the size each gives (nil: no entry, the size was set with FO2_RENDER)
    if (fo2ScalePct && fo2NativeW && fo2NativeH) {
        unsigned scaleIndex = 0;
        for (unsigned i = 0; i < 4; ++i) if (kPortScales[i] == fo2ScalePct) scaleIndex = i;
        n += std::snprintf(head + n, sizeof head - n, "local portScale, portScales = %u, {", scaleIndex);
        for (unsigned pct : kPortScales)
            n += std::snprintf(head + n, sizeof head - n, " { %u, \"%u%%  %ux%u\" },", pct, pct,
                               std::max(320u, (fo2NativeW * pct / 100) & ~1u), std::max(240u, (fo2NativeH * pct / 100) & ~1u));
        n += std::snprintf(head + n, sizeof head - n, " }\n");
    } else {
        n += std::snprintf(head + n, sizeof head - n, "local portScale, portScales = 0, nil\n");
    }
    return head + std::string(R"lua(if PC and menu_options and options_game_pc and options_controller then
  local W = ConvertToWString
  local caps = { 30, 60, 90, 120 }
  local capItem = { title=W("FRAME RATE LIMIT"), type=TYPE_VALUE, category="", setting="",
    data = { W("30 FPS"), W("60 FPS"), W("90 FPS"), W("120 FPS") } }
  local swapItem = { title=W("FACE BUTTONS"), type=TYPE_VALUE, category="", setting="",
    data = { W("Standard"), W("Swapped (A/B, X/Y)") } }
  table.insert(options_game_pc, 7, capItem)
  local scaleItem
  if portScales then
    local names = {}
    for i, s in ipairs(portScales) do names[i] = W(s[2]) end
    scaleItem = { title=W("RENDER SCALE (RESTART)"), type=TYPE_VALUE, category="", setting="", data = names }
    table.insert(options_game_pc, 7, scaleItem)
  end
  local menusItem
  if portMenus then
    menusItem = { title=W("MENUS"), type=TYPE_VALUE, category="", setting="", data = { W("Full screen"), W("4:3") } }
    table.insert(options_game_pc, 7, menusItem)
  end
  table.insert(options_controller, swapItem)
  local function bind(item, get, set)
    local o = item.frame and item.frame.value
    if not o then return end
    o.getValue = function(self) return get() end
    o.setValue = function(self, value) set(value) end
    o:setTitle()
  end
  local init = menu_options.init
  function menu_options.init(self)
    init(self)
    bind(capItem, function() return portCap end, function(v) portCap = v; GetPaletteColor(4607900 + caps[v + 1]) end)
    if scaleItem then
      bind(scaleItem, function() return portScale end, function(v) portScale = v; GetPaletteColor(4608000 + portScales[v + 1][1]) end)
    end
    bind(swapItem, function() return portSwap end, function(v) portSwap = v; GetPaletteColor(4607890 + v) end)
    if menusItem then
      bind(menusItem, function() return portMenus end, function(v) portMenus = v; GetPaletteColor(4607895 + 1 - v) end)
    end
  end
end
)lua");
}

// Lua added at the end of main.bed: the PC release labels its menus with keyboard keys (Enter, Esc, Delete). They are
// drawn with the letters printed on the console's buttons instead, from the game's own control_keys.tga (loaded on
// every platform). The buttons do the same thing on every console, by position (bottom confirms, right goes back,
// left is the menus' extra action, R1 launches the driver: host/sdl_gamepad.h); only their letters differ.
// FO2_BUTTON_LABELS: nintendo (default: most handhelds PortMaster runs on, the R36S, RG351, RG34XX: bottom B, right A,
// left Y, top X), xbox (bottom A, right B, left X, top Y), playstation (cross, circle, square), keys (the PC's keys).
// The help bar takes the engine's button ids (BUTTON_OK... set here, read when a menu calls GUI:SetHelpButtons);
// message boxes and lobbies take the images by name (enter_btn...), loaded again from the chosen glyphs.
static std::string fo2ButtonLabels() {
    const char* e = std::getenv("FO2_BUTTON_LABELS");
    const std::string v = e && *e ? e : "nintendo";
    return v == "xbox" || v == "playstation" || v == "keys" ? v : "nintendo";
}
static std::string fo2MainScript() {
    // main.bed ends with main(), which reads the menus and their images: this runs after it.
    const std::string labels = fo2ButtonLabels();
    // confirm (bottom), back (right), extra (left): engine ids and image names
    const char* ids[3]; const char* glyphs[3];
    if (labels == "xbox") { ids[0] = "BUTTON_XBOX_A"; ids[1] = "BUTTON_XBOX_B"; ids[2] = "BUTTON_XBOX_X"; glyphs[0] = "xbox_a"; glyphs[1] = "xbox_b"; glyphs[2] = "xbox_x"; }
    else if (labels == "playstation") { ids[0] = "BUTTON_PS2_CROSS"; ids[1] = "BUTTON_PS2_CIRCLE"; ids[2] = "BUTTON_PS2_SQUARE"; glyphs[0] = "ps2_cross"; glyphs[1] = "ps2_circle"; glyphs[2] = "ps2_square"; }
    else { ids[0] = "BUTTON_XBOX_B"; ids[1] = "BUTTON_XBOX_A"; ids[2] = "BUTTON_XBOX_Y"; glyphs[0] = "xbox_b"; glyphs[1] = "xbox_a"; glyphs[2] = "xbox_y"; }
    char text[1400];
    std::snprintf(text, sizeof text, R"lua(
if PC and %s and %s and %s then
  BUTTON_OK = %s
  BUTTON_BACK = %s
  BUTTON_EXTRA = %s
  BUTTON_INFO = %s
end
if PC and type(control_keys) == "table" and control_keys.%s and CreateSubImages and LoadResources then
  pcall(function()
    local k = control_keys
    LoadResources(CreateSubImages("control_keys.tga", { enter_btn = k.%s, esc_btn = k.%s,
      delete_btn = k.%s, ragdoll_btn = k.ps2_r1 }, control_keys_size))
  end)
end
)lua", ids[0], ids[1], ids[2], ids[0], ids[1], ids[2], ids[2], glyphs[0], glyphs[0], glyphs[1], glyphs[2]);
    return text;
}
static bool fo2PadGlyphsEnabled() {
    static const bool on = fo2ButtonLabels() != "keys";
    return on;
}

static void fo2SelectOpenSpyCatalog() {
    if (fo2PortSetting()) return;
    if (g_eax != openSpySelectPC && g_eax != openSpySelectZoom) return;
    const char* selected = g_eax == openSpySelectPC ? openSpyPC : openSpyZoom;
    if (void* id = fo2OpenSpyGameId()) {
        std::memcpy(id, selected, sizeof openSpyPC);
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","OpenSpy catalog: %s",selected);
    }
    g_eax = 34; // A valid palette index for the unused return value.
}

// FO2_ONLINE=0 (fo2.env): the multiplayer menu keeps LAN only, its online entry is taken out.
static bool fo2OnlineEnabled() {
    static const bool on = [] { const char* e = std::getenv("FO2_ONLINE"); return !e || e[0] != '0'; }();
    return on;
}

static std::string fo2MultiplayerMenuScript() {
    if (!fo2OnlineEnabled()) {
        std::printf("[FO2] online play off (FO2_ONLINE=0)\n");
        return R"lua(
if PC and menu_multiplayer then
  local create = menu_multiplayer.create
  function menu_multiplayer.create(self)
    create(self)
    table.remove(self.items, 2)
  end
end
)lua";
    }
    // guestLanguage is not the language the game shows (it stays "Spanish" by default here while the menus are in
    // English), so the caption is the same for everyone.
    std::u16string_view label = u"Online";

    // The guest uses a UTF-16 byte string for literal menu captions.
    std::string script = "\nlocal onlineLabel = \"";
    for (char16_t unit : label) {
        char escaped[9];
        std::snprintf(escaped, sizeof escaped, "\\%03u\\%03u", unsigned(unit & 0xff), unsigned(unit >> 8));
        script += escaped;
    }
    // Lua passes the catalog choice through GetPaletteColor. The online
    // instance must be recreated when switching catalogs in the same process.
    script += R"lua("
if PC and menu_multiplayer then
  local create = menu_multiplayer.create
  local activeCatalog
  local function enterOnline(catalog, original)
    if activeCatalog ~= catalog then
      if GameSpy.HasInstance() then GameSpy.DeleteInstance() end
      GetPaletteColor(catalog)
      activeCatalog = catalog
    end
    original()
  end
  function menu_multiplayer.create(self)
    create(self)
    local original = self.items[2][2]
    self.items[2][1] = onlineLabel .. ConvertToWString(" (PC)")
    self.items[2][2] = function() enterOnline(4607880, original) end
    table.insert(self.items, 3, MENUITEM(onlineLabel .. ConvertToWString(" (Zoom Platform)"),
      function() enterOnline(4607881, original) end, ICON(self,"icon_online")))
  end
end
)lua";
    return script;
}

static void fo2MultiplayerMenuScriptRead() {
    static thread_local uint32_t scriptBuffer = 0, scriptFile = 0;
    static thread_local std::string_view remaining;
    // Append at EOF, after the original bytes have reached the checksum callback.
    const uint32_t sizeOut = read32(g_esp + 0x10);
    const uint32_t buffer = g_esi, count = read32(sizeOut);
    if (buffer < 4 || count > 512) return;
    if (count) {
        const uint32_t file = read32(buffer - 4);
        if (buffer != scriptBuffer || file != scriptFile) remaining = {};
        const std::string_view chunk(static_cast<const char*>(ptr(buffer, count)), count);
        // FO2_SCRIPT_TRACE=1: the name in each script's header as it is read
        static const bool trace = [] { const char* e = std::getenv("FO2_SCRIPT_TRACE"); return e && e[0] == '1'; }();
        if (trace && buffer != scriptBuffer) {
            const size_t at = chunk.find("--// ");
            if (at != std::string_view::npos)
                NFS_RUNTIME_LOG(ANDROID_LOG_INFO, "NFSU2", "[FO2 SCRIPT] %.*s", int(std::min<size_t>(40, chunk.size() - at)), chunk.data() + at);
        }
        // The scripts that get an addition, recognised by the name in their header.
        const std::string* script = nullptr;
        if (chunk.find("--// MultiplayerMenu.bed") != std::string_view::npos && fo2OpenSpyGameId()) {
            static const std::string multiplayer = fo2MultiplayerMenuScript();
            script = &multiplayer;
        } else if (chunk.find("--// OptionsMenu.bed\r") != std::string_view::npos && fo2PortOptionsEnabled()) {
            // Built again at each read: the game reloads this script after a race, and the entry must show the
            // limit chosen since (a copy made once kept showing the first value).
            static std::string options;
            options = fo2OptionsMenuScript();
            script = &options;
        } else if (chunk.find("--// main.bed\r") != std::string_view::npos && fo2PadGlyphsEnabled()) {
            static const std::string mainScript = fo2MainScript();
            script = &mainScript;
        }
        if (script) {
            NFS_RUNTIME_LOG(ANDROID_LOG_INFO, "NFSU2", "[FO2] %zu bytes of Lua added to a menu script", script->size());
            scriptBuffer = buffer;
            scriptFile = file;
            remaining = *script;
        }
        return;
    }
    if (remaining.empty() || buffer != scriptBuffer || read32(buffer - 4) != scriptFile) return;
    const uint32_t added = std::min<size_t>(512, remaining.size());
    std::memcpy(ptr(buffer, added), remaining.data(), added);
    write32(sizeOut, added);
    remaining.remove_prefix(added);
}
// 0x41A7F0 (eax = a car's engine sound state, [esp+4] = milliseconds since its last update) smooths the engine speed (+0x64),
// the load (+0x68) and a start-up wobble (+0xA0, +0xA4) from one update to the next, and divides by that time. A state value
// that is not finite once stays so for the whole race: every band of the engine sound is then played at volume 0 (user
// report: the player's car silent in about one race in three, its jet flames missing too). FO2_ENGINE_GUARD: 1 (default) a
// time step that is not positive becomes 1 ms and non-finite state is put back to rest; 2 only logs; 0 off.
static void fo2EngineSoundGuard(){
    static const int mode=[]{const char* e=std::getenv("FO2_ENGINE_GUARD");return e?std::atoi(e):1;}();
    if(!mode)return;
    const uint32_t o=g_eax;
    const auto rf=[](uint32_t va){uint32_t raw=read32(va);float v;std::memcpy(&v,&raw,4);return v;};
    const auto wf=[](uint32_t va,float v){uint32_t raw;std::memcpy(&raw,&v,4);write32(va,raw);};
    static int logged=0;
    const float dt=rf(g_esp+4);
    if(!(dt>0.0f)){
        if(logged<12){++logged;NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","[FO2 ENGINE] state %08x: time step %g ms%s",o,double(dt),mode==1?", 1 ms used":"");}
        if(mode==1)wf(g_esp+4,1.0f);
    }
    for(uint32_t at=0x60;at<0xC4;at+=4){
        const float v=rf(o+at);
        if(std::isfinite(v))continue;
        if(logged<12){++logged;NFS_RUNTIME_LOG(ANDROID_LOG_WARN,"NFSU2","[FO2 ENGINE] state %08x +%02x = %g (target speed %g, speed %g, load %g, wobble %g %g, time step %g)%s",
            o,at,double(v),double(rf(o+0x24)),double(rf(o+0x64)),double(rf(o+0x68)),double(rf(o+0xA0)),double(rf(o+0xA4)),double(dt),mode==1?": repaired":"");}
        if(mode!=1)continue;
        if(at==0x64){float t=rf(o+0x24);const float lo=rf(o+0x34),hi=rf(o+0x38);if(!std::isfinite(t))t=lo;if(std::isfinite(lo)&&t<lo)t=lo;if(std::isfinite(hi)&&t>hi)t=hi;wf(o+at,std::isfinite(t)?t:0.0f);}
        else wf(o+at,0.0f);
    }
}
// Widescreen, 3D (FO2_WIDESCREEN=0 off). FlatOut 2 gives every camera a horizontal field of view and makes the view's
// height 3/4 of its width (0x551970 (fov, h/w, near, far): h/w from the video object's aspect pair at 0x69BE18 /
// 0x69BE1C, 4 and 3). On a render size of another shape that 4:3 view was stretched. Before the function returns
// (0x5519B0, eax = the frustum: left/right at +0, +4, bottom/top at +8, +0xC, as near-plane extents) left and right
// are scaled by h/w x the render's width/height: the same height of view, more of the scene at the sides (hor+). The
// culling uses this frustum too; the screen's projection gets the same shape in the GLES layer (d3d9_gles.cpp,
// wideScale). On a narrower render size (1:1) the top and bottom are moved out instead. 4:3 is left as it was.
static bool fo2WidescreenEnabled(){
    static const bool on=[]{const char* e=std::getenv("FO2_WIDESCREEN");return !e||e[0]!='0';}();
    return on;
}
static void fo2WidenFrustum(){
    if(!fo2WidescreenEnabled())return;
    const uint32_t w=renderWidth.load(std::memory_order_relaxed),h=renderHeight.load(std::memory_order_relaxed);
    if(!w||!h)return;
    const auto rf=[](uint32_t va){uint32_t raw=read32(va);float v;std::memcpy(&v,&raw,4);return v;};
    const auto wf=[](uint32_t va,float v){uint32_t raw;std::memcpy(&raw,&v,4);write32(va,raw);};
    const float k=rf(g_esp+8)*float(w)/float(h);
    static bool logged=false;
    if(!logged){logged=true;NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","[FO2] widescreen %ux%u: frustum x%g",w,h,double(k));}
    if(!(k>0.2f&&k<5.f)||std::fabs(k-1.f)<1e-3f)return;
    const uint32_t f=g_eax;
    if(k>1.f){wf(f,rf(f)*k);wf(f+4,rf(f+4)*k);}            // wider: more at the sides
    else{wf(f+8,rf(f+8)/k);wf(f+0xC,rf(f+0xC)/k);}         // narrower (1:1): more above and below
}
extern "C" void recomp_hook(uint32_t va){
    if(va==0x0056C850u){
        lastRacePhysics.store(std::chrono::steady_clock::now().time_since_epoch().count(),std::memory_order_relaxed);physicsSteps.fetch_add(1,std::memory_order_relaxed);physicsStepsAll.fetch_add(1,std::memory_order_relaxed);
        // FO2_PHYSICS_HALF=1: the game runs a tick every 10 ms and steps its physics world in each. The world step takes
        // its time step as an argument ([esp+8], 0.01) and its forces are computed inside it: here it runs one tick in
        // two with 0.02, the cars' own logic staying at 100 Hz. Slow CPUs only: the handling can change.
        static const bool half=[]{const char* e=std::getenv("FO2_PHYSICS_HALF");return e&&e[0]=='1';}();
        if(half){
            static uint32_t tick=0;
            if(++tick&1)g_recomp_skip_function=1;
            else{const float dt=0.02f;uint32_t bits;std::memcpy(&bits,&dt,4);write32(g_esp+8,bits);}
        }
    }
    // 0x451386: the game has just set its video system's "on" flag (0x8DA61C, read only by the AVI player
    // 0x4C8F00). The videos (menu backgrounds, attract demos) are decoded by the system's FFmpeg
    // (native/fo2_video.c); without it the flag is cleared and every video takes the player's own "no video" path.
    // FO2_VIDEOS=0 / 1 forces them off / on.
    else if(va==0x00451386u){
        const char* e=std::getenv("FO2_VIDEOS");
        if(!(e?e[0]=='1':fo2_video_available()!=0))write32(0x8DA61Cu,0);
    }
    else if(va==0x0041A7F0u)fo2EngineSoundGuard();
    else if(va==0x005519B0u)fo2WidenFrustum();
    else if(va==0x004C8320u)fo2_video_close(g_esi);   // the player (esi) closes its streams
    else if(va==0x00524276u)fo2CameraScriptRead();
    else if(va==0x00524294u)fo2MultiplayerMenuScriptRead();
    else if(va==0x004622DAu)fo2SelectOpenSpyCatalog();
    else if(va==0x005021D8u||va==0x00502185u)fo2TransferOpenSpyChecksum(va==0x00502185u);
    // 0x4C8F00 (player*, file name, flags): the Zoom release's logo takes the place of the first boot movie.
    else if(va==0x004C8F00u){
        static const bool skip=[]{const char* e=std::getenv("FO2_SKIP_LOGO");return !e||e[0]!='0';}();
        const uint32_t name=read32(g_esp+8);
        if(skip&&name&&std::memcmp(ptr(name,22),"data/video/nvidia.avi",22)==0){g_eax=0;g_recomp_skip_function=1;}
    }
    // 0x5B06A0 rejects any adapter mode narrower than 512 or lower than 384. The mode EnumAdapterModes just wrote to
    // [esp+0x1C] / [esp+0x20] is raised for the two compares and restored right after them (RG351P: 480x320).
    else if(va==0x005B06FAu){
        fo2ModeWidth=read32(g_esp+0x1C);fo2ModeHeight=read32(g_esp+0x20);
        if(fo2ModeWidth<0x200u)write32(g_esp+0x1C,0x200u);
        if(fo2ModeHeight<0x180u)write32(g_esp+0x20,0x180u);
    }
    else if(va==0x005B0716u){write32(g_esp+0x1C,fo2ModeWidth);write32(g_esp+0x20,fo2ModeHeight);}
    // 0x4207AA: `call FSOUND_Init` with (mixrate, 64, 0x2000) on the stack. With no hardware buffers (the
    // runtime's DirectSound has none) FMOD mixes every sound in those 64 software channels, and a crash's
    // debris sounds stole each other's channels: cut off half way. FO2_FMOD_CHANNELS (default 128, 0 = as
    // the game asks).
    else if(va==0x004207AAu){
        static const uint32_t channels=[]{const char* e=std::getenv("FO2_FMOD_CHANNELS");return e?uint32_t(std::atoi(e)):128u;}();
        NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","FSOUND_Init(%u Hz, %u channels, 0x%x)%s",read32(g_esp),read32(g_esp+4),read32(g_esp+8),
                        channels&&channels<=1024?": channels raised":"");
        if(channels&&channels<=1024)write32(g_esp+4,channels);
    }
    // FO2_FMOD_TRACE=1: the FMOD entries the game's sound layer calls most (config/hooks.txt), with their first
    // four stack arguments, the time and the caller's thread (the debris sounds that stop as soon as they start).
    // Not every entry takes four arguments (0x615B31 is `ret 4`: the channel only): the rest is the caller's
    // stack, read here, never written.
    else if(va>=0x00610000u&&va<0x00630000u){
        if(va==0x0061AB73u)fmodStartGain(read32(g_esp+4),read32(g_esp+8));
        static const bool trace=[]{const char* e=std::getenv("FO2_FMOD_TRACE");return e&&e[0]=='1';}();
        static std::atomic<uint32_t> budget{200000};
        if(trace&&budget.fetch_sub(1,std::memory_order_relaxed)>0){
            static const auto t0=std::chrono::steady_clock::now();
            const double ms=std::chrono::duration<double,std::milli>(std::chrono::steady_clock::now()-t0).count();
            std::printf("[FMOD] %10.2f %08x(%08x %08x %08x %08x)%s\n",ms,va,read32(g_esp+4),read32(g_esp+8),read32(g_esp+12),read32(g_esp+16),
                        nfsIsGameThread()?"":" (other thread)");
            // PlaySoundEx (0x616483): the FSOUND_SAMPLE it plays, once per sample (its length and format fields)
            if(va==0x00616483u){
                static std::set<uint32_t> dumped;const uint32_t sample=read32(g_esp+8);
                if(sample&&dumped.insert(sample).second){
                    std::string line;char item[12];
                    for(uint32_t i=0;i<40;++i){std::snprintf(item,sizeof item," %08x",read32(sample+0x100+4*i));line+=item;}   // after the 256-byte name
                    std::printf("[FMOD] sample %08x:%s\n",sample,line.c_str());
                }
            }
        }
    }
}
// The in-race pause menu: in a single race it stops the physics, but in a LAN race the race goes on under it, so the pad
// stayed on its race mapping and the confirm button sent accelerate (the quit confirmation could not be validated).
// Memory snapshots of a single race, pause opened and closed twice (docs/NOTES.md): 0x8DA4EC, 0x8DA4F8, 0x8DA514 and
// the menu layer's 0x8DBE34 are 1 exactly while it is open, 0 otherwise. Either one counts. FO2_PAUSE_FLAG=0: physics only.
static bool fo2PauseMenuOpen(){
    static const bool on=[]{const char* e=std::getenv("FO2_PAUSE_FLAG");return !(e&&e[0]=='0');}();
    if(!on||!memory)return false;
    return read32(0x008DBE34u)==1u||read32(0x008DA4ECu)==1u;
}
bool fo2InRace(){
    const int64_t last=lastRacePhysics.load(std::memory_order_relaxed);
    const bool stepping=last&&std::chrono::steady_clock::now().time_since_epoch().count()-last<int64_t(std::chrono::nanoseconds(std::chrono::milliseconds(300)).count());
    return stepping&&!fo2PauseMenuOpen();
}
extern "C" int fo2InRaceC(){return fo2InRace()?1:0;}   // for the D3D9 layer (d3d9_gles.cpp decideWide)
void setGuestPad(const float axes[6],uint32_t buttons,int hatX,int hatY){
    std::lock_guard<std::mutex> lock(inputMutex);
    for(unsigned i=0;i<6;++i)inputPad.axis[i]=std::max(-1.f,std::min(1.f,axes[i]));
    inputPad.buttons=buttons;inputPad.hatX=hatX;inputPad.hatY=hatY;
}
void setGuestPadConnected(bool connected){
    std::lock_guard<std::mutex> lock(inputMutex);
    if(connected!=inputPadConnected)NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Gamepad %s",connected?"connected":"disconnected");
    inputPadConnected=connected;if(!connected)inputPad=InputPad{};
}
bool guestGamepadInUse(){return inputPadAcquired.load()>0;}
void setGuestDisplaySize(unsigned width,unsigned height){displayWidth=width;displayHeight=height;}
void setGuestResolution(unsigned width,unsigned height){
    std::lock_guard<MachineMutex> lock(machine);if(memory)return;
    if(width<320||height<240||width>8192||height>8192){renderWidth=renderHeight=0;return;}
    renderWidth=width;renderHeight=height;
#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
    setD3D9RenderSize(width,height);
#endif
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Selected render resolution %ux%u",width,height);
}
void setGuestFrameLimit(unsigned framesPerSecond){
    frameLimit=(framesPerSecond>=30&&framesPerSecond<=240)?framesPerSecond:0;
    // The game paces itself to 1/60 s; let it run at the cap (uncapped: the 120 Hz display).
    nfs_widescreen_set_frame_rate(frameLimit.load()?frameLimit.load():120);
    NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Android frame limit %u FPS (0 means uncapped)",frameLimit.load());
}
void setGuestKey(unsigned scan,bool down){if(scan>=256)return;std::lock_guard<std::mutex> lock(inputMutex);if(bool(inputKeys[scan])==down)return;inputKeys[scan]=down?0x80:0;recordInputKey(scan,down);enqueueGuestKey(scan,down);}
void clearGuestInput(){std::lock_guard<std::mutex> lock(inputMutex);for(unsigned scan=0;scan<256;++scan)if(inputKeys[scan]){recordInputKey(scan,false);enqueueGuestKey(scan,false);}inputKeys.fill(0);inputMouseButtons.fill(0);inputMouseX=inputMouseY=inputMouseZ=0;}
void setGuestPointer(float x,float y,int phase){
    guestPointerX=std::clamp(x,0.f,1.f);guestPointerY=std::clamp(y,0.f,1.f);
    if(phase!=1){std::lock_guard<std::mutex> lock(inputMutex);inputMouseButtons[0]=phase==0?0x80:0;}
    enqueueGuestPointer(phase);
}
void getGuestPointer(float& x,float& y){x=guestPointerX.load();y=guestPointerY.load();}
// The cursor the game selected (SetCursor), for the D3D9 layer to draw at the pointer; null while hidden
// (ShowCursor count below 0) or before the game loaded one.
extern "C" const uint32_t* guestCursorImage(int* width,int* height,int* hotX,int* hotY,float* x,float* y){
    if(cursorVisibility<0||!currentCursor)return nullptr;
    std::shared_ptr<const win32x::CursorImage> image;
    {std::lock_guard<std::mutex> lock(win32x::cursorMutex);auto it=win32x::cursorImages.find(currentCursor);image=it!=win32x::cursorImages.end()?it->second:win32x::firstCursor;}
    if(!image)return nullptr;   // images live until exit (DestroyCursor keeps them)
    *width=image->width;*height=image->height;*hotX=image->hotX;*hotY=image->hotY;*x=guestPointerX.load();*y=guestPointerY.load();
    return image->rgba.data();
}
bool guestCursorIsCrosshair(){
    if(cursorVisibility<0||!currentCursor)return false;
    std::lock_guard<std::mutex> lock(win32x::cursorMutex);auto it=win32x::cursorImages.find(currentCursor);
    return it!=win32x::cursorImages.end()&&it->second->crosshair;
}
extern "C" int as2CursorIsCrosshair(){return guestCursorIsCrosshair()?1:0;}   // for the D3D9 layer's overlay
void turnGuestWheel(int notches){enqueueGuestWheel(notches);}
void setGuestRightButton(bool down){
    {std::lock_guard<std::mutex> lock(inputMutex);inputMouseButtons[1]=down?0x80:0;}
    enqueueGuestRightButton(down);
}
void typeGuestText(const std::vector<uint32_t>& characters){enqueueGuestText(characters);}
void setGuestOnlineServer(const std::string& host){std::lock_guard<MachineMutex> lock(machine);if(!memory&&!host.empty())onlineServer=host;}
void setGuestWidescreen(bool enabled){std::lock_guard<MachineMutex> lock(machine);if(!memory)guestWidescreen=enabled;}
void setGuestLanguage(const char* language){
    std::lock_guard<MachineMutex> lock(machine);if(memory)return;
    if(language){
        if(std::strcmp(language,"English")==0||std::strcmp(language,"english")==0||std::strcmp(language,"en")==0||std::strcmp(language,"English UK")==0||std::strcmp(language,"English US")==0){
            guestLanguage="English UK";
            NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Selected guest language: %s",guestLanguage.c_str());
            return;
        }
    }
    for(const char* known:{"Spanish","English UK","French","German","Italian","Dutch","Swedish","Danish","Japanese","Korean","Chinese (Traditional)","Thai"})
        if(language&&std::strcmp(known,language)==0){guestLanguage=known;NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","Selected guest language: %s",known);return;}
    guestLanguage="Spanish";
}

// D3D9 bridge (R36S render thread): wait for the render thread with the guest machine released.
void d3d9BridgeWaitWithoutMachine(const std::function<void()>& wait){
    if(!machineLease||!machineLease->owns_lock()||!machine.heldByMe()){wait();return;}
    State saved;saved.save();machineLease->unlock();
    try{wait();}catch(...){machineLease->lock();saved.load();throw;}
    machineLease->lock();saved.load();
}
extern "C" bool nfsParallelGuest(){return parallelGuest;}
// Crash report (SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT): what faulted, the guest registers as last synchronised by this
// thread, and the host call chain by frame pointers (the lifted functions are host functions, so this is the guest's call
// chain: resolve the addresses with the binary's symbol table). Written to stderr, which the launcher sends to log.txt.
#include <signal.h>
#include <ucontext.h>
static void nfsCrashHandler(int sig,siginfo_t* info,void* context){
    static std::atomic<int> entered{0};
    if(entered.fetch_add(1))_exit(128+sig);
    const ucontext_t* uc=static_cast<const ucontext_t*>(context);
    const uint64_t pc=uc->uc_mcontext.pc,lr=uc->uc_mcontext.regs[30];uint64_t fp=uc->uc_mcontext.regs[29];
    const uint64_t address=reinterpret_cast<uint64_t>(info->si_addr);
    char name[32]="?";pthread_getname_np(pthread_self(),name,sizeof name);
    std::fprintf(stderr,"[FO2 CRASH] signal %d, address %llx",sig,static_cast<unsigned long long>(address));
    if(address>=NFS_FIXED_GUEST_BASE&&address<NFS_FIXED_GUEST_BASE+0x100000000ULL)std::fprintf(stderr," (guest %08llx)",static_cast<unsigned long long>(address-NFS_FIXED_GUEST_BASE));
    std::fprintf(stderr,", pc %llx lr %llx, thread %s (guest thread %u)\n",static_cast<unsigned long long>(pc),static_cast<unsigned long long>(lr),name,guestThreadId);
    std::fprintf(stderr,"[FO2 CRASH] guest eax %08x ecx %08x edx %08x ebx %08x esp %08x ebp %08x esi %08x edi %08x\n",g_eax,g_ecx,g_edx,g_ebx,g_esp,g_ebp,g_esi,g_edi);
    std::fprintf(stderr,"[FO2 CRASH] chain: %llx %llx",static_cast<unsigned long long>(pc),static_cast<unsigned long long>(lr));
    for(int i=0;i<40&&fp>0x10000&&!(fp&7);++i){
        const uint64_t* frame=reinterpret_cast<const uint64_t*>(fp);
        const uint64_t next=frame[0],ret=frame[1];
        std::fprintf(stderr," %llx",static_cast<unsigned long long>(ret));
        if(next<=fp)break;
        fp=next;
    }
    std::fprintf(stderr,"\n");std::fflush(stderr);
    signal(sig,SIG_DFL);raise(sig);
}
extern "C" void nfsInstallCrashHandler(){
    struct sigaction action{};action.sa_sigaction=nfsCrashHandler;action.sa_flags=SA_SIGINFO;sigemptyset(&action.sa_mask);
    for(int sig:{SIGSEGV,SIGBUS,SIGILL,SIGFPE,SIGABRT})sigaction(sig,&action,nullptr);
}

#if defined(__ANDROID__) || defined(NFS_D3D9_BACKEND)
// Cacheable D3D9 COM entry: the method comes from the call's VA (nfs_icall_va), not from a lookup side
// effect, so call sites can cache it (arm64_guest.h NFS_ICALL_RESOLVE).
// Indirect calls to D3D9 COM methods land here (cached per call site). Queued/filtered calls (~28k per race
// frame) return without going through d3dDispatch; everything else (Present, synchronous calls) does.
extern "C" uint32_t getD3D9PresentCount();
static void d3dDispatchFromCallVa(){
    const uint32_t token=nfs_icall_va;
    // NFSU2_D3D_GENERIC_STATS=1: which methods still take this generic path (logged every 600 frames)
    static const bool genericStats=std::getenv("NFSU2_D3D_GENERIC_STATS")!=nullptr;
    if(__builtin_expect(genericStats,0)){
        static std::unordered_map<uint32_t,uint64_t> counts;static uint32_t lastReport=0;++counts[token];
        const uint32_t frame=getD3D9PresentCount();
        if(frame>=lastReport+600){lastReport=frame;std::vector<std::pair<uint64_t,uint32_t>> rows;for(auto& c:counts)rows.push_back({c.second,c.first});
            std::sort(rows.rbegin(),rows.rend());std::string line;
            for(size_t i=0;i<rows.size()&&i<12;++i)line+=" k"+std::to_string((rows[i].second-0x7e000000u)/4096)+"/m"+std::to_string(((rows[i].second-0x7e000000u)%4096)/16)+"="+std::to_string(rows[i].first/600);
            NFS_RUNTIME_LOG(ANDROID_LOG_INFO,"NFSU2","[D3D9 generic] calls per frame:%s",line.c_str());counts.clear();}
    }
    if(parallelGuest&&token!=0x7e002110u){
        uint32_t args[12];std::memcpy(args,ptr(g_esp+4,48),48);uint32_t count=0,result;
        if(dispatchGuestD3D9TryDefer(token,args,&count,&result)){
            if(__builtin_expect(nfs_fx_cap_depth!=0,0))nfs_fx_capture(token,args,count,1);
            qpcStreak=0;g_eax=result;g_esp+=4+count*4;return;}
    }
    d3dToken=token;d3dDispatch();}
// Effect state memo (src/runtime/fx_cache.c): replay a recorded deferred device call.
extern "C" int nfsD3dReplay(uint32_t token,const uint32_t* args){
    uint32_t a[12]={};std::memcpy(a,args,9*4);uint32_t count=0,result=0;
    return dispatchGuestD3D9TryDefer(token,a,&count,&result)?1:0;
}
#if defined(NFS_R36S)
// Device method calls from the lifted code, one handler per method (D3D9 device methods 0..118): the arguments stay on
// the guest stack and go straight to the bridge's shortcut (d3d9_render_thread.inc); anything it does not take, and
// calls made while the effect memo captures (nfs_fx_cap_depth), take the generic path.
extern "C" int nfsD3dShortcutsEnabled();
extern "C" int nfsD3dDeviceCallShortcut(uint32_t method,const uint32_t* args,uint32_t* count);
template<uint32_t Method>void d3dDeviceCallShortcut(){
    uint32_t count=0;const auto args=static_cast<const uint32_t*>(ptr(g_esp+4,36));
    if(nfsD3dDeviceCallShortcut(Method,args,&count)){
        if(__builtin_expect(nfs_fx_cap_depth!=0,0))nfs_fx_capture(nfs_icall_va,args,count,1);   // as the generic path
        qpcStreak=0;g_eax=0;g_esp+=4+count*4;return;}
    d3dDispatchFromCallVa();
}
template<std::size_t... Method>constexpr std::array<recomp_func_t,sizeof...(Method)> deviceShortcutTable(std::index_sequence<Method...>){
    return {{&d3dDeviceCallShortcut<uint32_t(Method)>...}};
}
// AddRef (1) / Release (2) of textures, cube textures, vertex and index buffers (kinds 3, 4, 6, 7).
extern "C" int nfsD3dReferenceShortcut(uint32_t kind,uint32_t method,const uint32_t* args,uint32_t* result);
template<uint32_t Kind,uint32_t Method>void d3dReferenceShortcut(){
    uint32_t result=0;const auto args=static_cast<const uint32_t*>(ptr(g_esp+4,36));
    if(nfsD3dReferenceShortcut(Kind,Method,args,&result)){
        if(__builtin_expect(nfs_fx_cap_depth!=0,0))nfs_fx_capture(nfs_icall_va,args,1,1);   // as the generic path
        qpcStreak=0;g_eax=result;g_esp+=8;return;}
    d3dDispatchFromCallVa();
}
recomp_func_t referenceShortcut(uint32_t kind,uint32_t method){
    switch(kind*4+method){
    case 3*4+1:return d3dReferenceShortcut<3,1>;case 3*4+2:return d3dReferenceShortcut<3,2>;
    case 4*4+1:return d3dReferenceShortcut<4,1>;case 4*4+2:return d3dReferenceShortcut<4,2>;
    case 6*4+1:return d3dReferenceShortcut<6,1>;case 6*4+2:return d3dReferenceShortcut<6,2>;
    case 7*4+1:return d3dReferenceShortcut<7,1>;case 7*4+2:return d3dReferenceShortcut<7,2>;
    default:return nullptr;
    }
}
constexpr uint32_t deviceMethodCount=119;
const std::array<recomp_func_t,deviceMethodCount> deviceCallShortcuts=deviceShortcutTable(std::make_index_sequence<deviceMethodCount>());
#endif
extern "C" recomp_func_t recomp_lookup_cacheable(uint32_t va){
    if(va>=0x7e001000u&&va<0x7e010000u&&!(va%16)){
        checkGuestProgress();
#if defined(NFS_R36S)
        const uint32_t kind=(va-0x7e000000u)/4096,method=((va-0x7e000000u)%4096)/16;
        if(kind==2&&method<deviceMethodCount&&nfsD3dShortcutsEnabled())return deviceCallShortcuts[method];
        if((method==1||method==2)&&nfsD3dShortcutsEnabled())if(recomp_func_t shortcut=referenceShortcut(kind,method))return shortcut;
#endif
        return d3dDispatchFromCallVa;
    }
    return nullptr;
}
#else
extern "C" recomp_func_t recomp_lookup_cacheable(uint32_t){return nullptr;}
#endif
