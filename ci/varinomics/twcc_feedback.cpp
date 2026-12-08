// Public-interface regression for the desktop GCC element. The pipeline and
// pacing task are real; packet departure/arrival reports are synthetic TWCC
// input, not a physical-network, capture, encoder or decoder measurement.
#include <gst/gst.h>
#include <gst/app/gstappsrc.h>

#include <algorithm>
#include <atomic>
#include <charconv>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

using namespace std::chrono_literals;

namespace {

void require(bool condition, const char* message)
{
    if (condition) return;
    std::fprintf(stderr, "FAIL: %s\n", message);
    std::exit(2);
}

struct Packet
{
    std::uint32_t sequence;
    std::uint64_t departure;
    std::uint64_t arrival;
    std::uint32_t size;
    bool lost = false;
};

// RTPTWCCPackets uses GValueArray in GStreamer's public feedback protocol.
// Replacing it with GArray would change the event's type and stop exercising
// the event actually emitted by rtpsession.
G_GNUC_BEGIN_IGNORE_DEPRECATIONS
GstEvent* feedback_event(const std::vector<Packet>& packets)
{
    auto* values = g_value_array_new(guint(packets.size()));
    for (const auto& packet : packets) {
        auto* fields = gst_structure_new("packet", "seqnum", G_TYPE_UINT, packet.sequence & 0xffffu,
            "local-ts", GST_TYPE_CLOCK_TIME, packet.departure,
            "remote-ts", GST_TYPE_CLOCK_TIME, packet.arrival,
            "size", G_TYPE_UINT, packet.size, "lost", G_TYPE_BOOLEAN, packet.lost, nullptr);
        GValue value = G_VALUE_INIT;
        g_value_init(&value, GST_TYPE_STRUCTURE);
        g_value_take_boxed(&value, fields);
        g_value_array_append(values, &value);
        g_value_unset(&value);
    }
    auto* fields = gst_structure_new("RTPTWCCPackets", "packets", g_value_array_get_type(), values, nullptr);
    g_value_array_free(values);
    return gst_event_new_custom(GST_EVENT_CUSTOM_UPSTREAM, fields);
}
G_GNUC_END_IGNORE_DEPRECATIONS

class Fixture
{
public:
    explicit Fixture(const char* factory)
    {
        m_pipe = gst_pipeline_new(nullptr);
        m_source = gst_element_factory_make("appsrc", nullptr);
        m_estimator = gst_element_factory_make(factory, nullptr);
        auto* sink = gst_element_factory_make("fakesink", nullptr);
        require(m_pipe && m_source && m_estimator && sink, "Cannot create the test pipeline elements.");
        g_object_set(m_source, "is-live", TRUE, "format", GST_FORMAT_TIME, nullptr);
        g_object_set(sink, "sync", FALSE, "async", FALSE, nullptr);
        g_object_set(m_estimator, "min-bitrate", 300'000u, "max-bitrate", 28'000'000u,
            "estimated-bitrate", 4'000'000u, nullptr);
        gst_bin_add_many(GST_BIN(m_pipe), m_source, m_estimator, sink, nullptr);
        require(gst_element_link_many(m_source, m_estimator, sink, nullptr), "Cannot link the test pipeline.");
        auto* caps = gst_caps_new_empty_simple("application/x-rtp");
        gst_app_src_set_caps(GST_APP_SRC(m_source), caps);
        gst_caps_unref(caps);
        m_feedback = gst_element_get_static_pad(m_estimator, "src");
        require(m_feedback != nullptr, "The estimator has no source pad.");
        gst_pad_add_probe(m_feedback, GST_PAD_PROBE_TYPE_BUFFER,
            [](GstPad*, GstPadProbeInfo*, gpointer self) {
                ++static_cast<Fixture*>(self)->delivered;
                return GST_PAD_PROBE_OK;
            }, this, nullptr);
        auto* clock = gst_system_clock_obtain();
        local_origin = gst_clock_get_time(clock) - 1'000 * GST_MSECOND;
        gst_object_unref(clock);
        require(gst_element_set_state(m_pipe, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE,
            "Cannot start the test pipeline.");
    }

    ~Fixture()
    {
        gst_element_set_state(m_pipe, GST_STATE_NULL);
        gst_object_unref(m_feedback);
        gst_object_unref(m_pipe);
    }

    Fixture(const Fixture&) = delete;
    Fixture& operator=(const Fixture&) = delete;

    guint rate() const
    {
        guint value = 0;
        g_object_get(m_estimator, "estimated-bitrate", &value, nullptr);
        return value;
    }

    void submit(const std::vector<Packet>& packets)
    {
        synthetic_gap_ms = packets.empty() || !m_last_departure ? -1 :
            static_cast<long long>((packets.front().departure - m_last_departure) / GST_MSECOND);
        for (const auto& packet : packets) m_last_departure = std::max(m_last_departure, packet.departure);
        // The estimator processes the event before appsrc's ordinary upstream
        // event handler. That handler's return value is not a feedback receipt.
        gst_pad_send_event(m_feedback, feedback_event(packets));
    }

    void picture(unsigned bytes)
    {
        // These sized buffers exercise pacing. Receiver feedback is supplied
        // separately; no RTP parsing or media decoding is claimed by this test.
        while (bytes) {
            const auto part = std::min(bytes, 1'200u);
            auto* buffer = gst_buffer_new_allocate(nullptr, part, nullptr);
            require(buffer != nullptr, "Cannot allocate a pacing buffer.");
            gst_buffer_memset(buffer, 0, 0, part);
            require(gst_app_src_push_buffer(GST_APP_SRC(m_source), buffer) == GST_FLOW_OK,
                "The pipeline refused a pacing buffer.");
            ++offered;
            bytes -= part;
        }
    }

    bool all_delivered() const
    {
        const auto deadline = std::chrono::steady_clock::now() + 2s;
        while (delivered != offered && std::chrono::steady_clock::now() < deadline) {
            std::this_thread::sleep_for(10ms);
        }
        return delivered == offered;
    }

    std::uint32_t sequence = 0;
    std::uint64_t local_origin = 0;
    static constexpr std::uint64_t remote_origin = 100'000 * GST_MSECOND;
    std::atomic_uint delivered = 0;
    unsigned offered = 0;
    long long synthetic_gap_ms = -1;

private:
    GstElement* m_pipe = nullptr;
    GstElement* m_source = nullptr;
    GstElement* m_estimator = nullptr;
    GstPad* m_feedback = nullptr;
    std::uint64_t m_last_departure = 0;
};

bool milliseconds(std::string_view text, unsigned& result)
{
    const auto parsed = std::from_chars(text.data(), text.data() + text.size(), result);
    return parsed.ec == std::errc{} && parsed.ptr == text.data() + text.size();
}

} // namespace

int main(int argc, char** argv)
{
    if (argc < 3) {
        std::fprintf(stderr, "usage: twcc_feedback PLUGIN FACTORY [--expect-preserved-budget|--expect-collapsed-budget] [--quiet-ms=N] [--sparse-ms=N] [--describe] [--discover]\n");
        return 2;
    }
    bool expect_preserved = false, expect_collapsed = false, describe = false, discover = false;
    unsigned quiet_ms = 2'100, sparse_ms = 600;
    for (int i = 3; i < argc; ++i) {
        const std::string_view argument(argv[i]);
        if (argument == "--expect-preserved-budget") expect_preserved = true;
        else if (argument == "--expect-collapsed-budget") expect_collapsed = true;
        else if (argument == "--describe") describe = true;
        else if (argument == "--discover") discover = true;
        else if (argument.starts_with("--quiet-ms=") && milliseconds(argument.substr(11), quiet_ms)) {}
        else if (argument.starts_with("--sparse-ms=") && milliseconds(argument.substr(12), sparse_ms)) {}
        else {
            std::fprintf(stderr, "Invalid argument: %s\n", argv[i]);
            return 2;
        }
    }
    require(quiet_ms <= 5'000 && sparse_ms >= 100 && sparse_ms <= 1'000, "Timing arguments are outside the test bounds.");
    gst_init(nullptr, nullptr);
    GError* error = nullptr;
    auto* filename = g_canonicalize_filename(argv[1], nullptr);
    GstPlugin* plugin = nullptr;
    if (discover) {
        auto* candidate = gst_element_factory_find(argv[2]);
        require(candidate != nullptr, "Factory discovery failed.");
        auto* loaded = gst_plugin_feature_load(GST_PLUGIN_FEATURE(candidate));
        gst_object_unref(candidate);
        require(loaded != nullptr, "Factory loading failed.");
        plugin = gst_plugin_feature_get_plugin(loaded);
        gst_object_unref(loaded);
    } else {
        plugin = gst_plugin_load_file(filename, &error);
    }
    g_free(filename);
    if (!plugin) {
        std::fprintf(stderr, "Cannot load the test plugin: %s\n", error ? error->message : "unknown error");
        g_clear_error(&error);
        return 2;
    }
    auto* factory = gst_element_factory_find(argv[2]);
    require(factory && g_strcmp0(gst_plugin_feature_get_plugin_name(GST_PLUGIN_FEATURE(factory)),
        gst_plugin_get_name(plugin)) == 0, "The requested factory does not belong to the supplied plugin.");
    gst_object_unref(factory);
    if (describe) {
        guint major = 0, minor = 0, micro = 0, nano = 0;
        gst_version(&major, &minor, &micro, &nano);
        std::printf("plugin_path=%s\nplugin_version=%s\ngstreamer_version=%u.%u.%u\n",
            gst_plugin_get_filename(plugin), gst_plugin_get_version(plugin), major, minor, micro);
        gst_object_unref(plugin);
        return 0;
    }
    gst_object_unref(plugin);

    Fixture fixture(argv[2]);
    std::fprintf(stderr, "FIXTURE synthetic_receiver_feedback=true quiet_ms=%u synthetic_sparse_sender_gap_ms=%u\n",
        quiet_ms, sparse_ms);
    const auto started = std::chrono::steady_clock::now();
    const auto trace = [&](const char* phase, const std::string& step, unsigned value, long long gap = -1) {
        const auto elapsed = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - started).count();
        std::printf("%s,%s,%u,%lld,%lld\n", phase, step.c_str(), value, static_cast<long long>(elapsed), gap);
    };
    std::printf("phase,step,value,wall_elapsed_ms,synthetic_first_packet_gap_ms\n");
    trace("initial", "0", fixture.rate());

    std::uint64_t send_ms = 0, arrival_ms = 0;
    const auto congested_bursts = [&](const char* phase) {
        for (unsigned step = 0; step < 15; ++step) {
            std::this_thread::sleep_for(110ms);
            std::vector<Packet> packets;
            for (unsigned n = 0; n < 100; ++n) {
                // Ten bursts per report. Each next burst adds 4 ms of delay.
                packets.push_back({++fixture.sequence, fixture.local_origin + send_ms * GST_MSECOND,
                    fixture.remote_origin + arrival_ms * GST_MSECOND, 1'200});
                ++send_ms;
                arrival_ms += n % 10 == 9 ? 5 : 1;
            }
            fixture.picture(120'000);
            fixture.submit(packets);
            trace(phase, std::to_string(step), fixture.rate(), fixture.synthetic_gap_ms);
        }
    };
    congested_bursts("congested");
    const auto before_idle = fixture.rate();
    require(before_idle > 300'000 && before_idle < 3'000'000,
        "The congestion precondition did not establish a reduced non-minimum budget.");
    std::this_thread::sleep_for(std::chrono::milliseconds(quiet_ms));
    trace("pure_silence", "0", fixture.rate());
    if (fixture.rate() != before_idle) return 3;

    // Return to the exact last packet: both timelines advanced after it.
    // The following healthy packets have equal sender and receiver gaps.
    send_ms = send_ms - 1 + quiet_ms;
    arrival_ms = arrival_ms - 5 + quiet_ms;
    for (unsigned step = 0; step < 5; ++step) {
        std::this_thread::sleep_for(std::chrono::milliseconds(sparse_ms));
        send_ms += sparse_ms;
        arrival_ms += sparse_ms;
        fixture.picture(1'200);
        fixture.submit({{++fixture.sequence, fixture.local_origin + send_ms * GST_MSECOND,
            fixture.remote_origin + arrival_ms * GST_MSECOND, 1'200}});
        trace("sparse_after_idle", std::to_string(step), fixture.rate(), fixture.synthetic_gap_ms);
    }
    const auto after_sparse = fixture.rate();
    trace("result", "before_idle", before_idle);
    trace("result", "after_sparse", after_sparse);

    congested_bursts("fresh_congestion");
    trace("result", "fresh_congestion", fixture.rate());
    trace("result", "offered_packets", fixture.offered);
    if (!fixture.all_delivered()) return 4;
    trace("result", "paced_packets", fixture.delivered.load());
    if (after_sparse > 300'000 && fixture.rate() >= after_sparse) return 5;

    {
        Fixture loss(argv[2]);
        std::uint64_t departure = 0;
        for (unsigned step = 0; step < 8; ++step) {
            std::this_thread::sleep_for(230ms);
            std::vector<Packet> packets;
            for (unsigned n = 0; n < 100; ++n) {
                packets.push_back({++loss.sequence, loss.local_origin + departure * GST_MSECOND,
                    loss.remote_origin + departure * GST_MSECOND, 1'200, n % 5 < 2});
                ++departure;
            }
            loss.picture(120'000);
            loss.submit(packets);
            trace("fresh_loss", std::to_string(step), loss.rate(), loss.synthetic_gap_ms);
        }
        if (loss.rate() >= 2'000'000) return 7;
        if (!loss.all_delivered()) return 4;
        trace("result", "fresh_loss", loss.rate());
    }
    if (expect_preserved && after_sparse != before_idle) return 6;
    if (expect_collapsed && after_sparse != 300'000) return 8;
    return 0;
}

