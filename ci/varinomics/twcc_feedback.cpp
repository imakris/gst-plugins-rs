// Public-interface regression for the desktop GCC element. The pipeline, the
// pacing task and the departures are real. The line that the reports describe is
// synthetic: this is no physical-network, capture, encoder or decoder measurement.
#include <gst/gst.h>
#include <gst/app/gstappsrc.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <mutex>
#include <string_view>
#include <thread>
#include <utility>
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
        auto* fields = gst_structure_new("packet", "local-ts", GST_TYPE_CLOCK_TIME, packet.departure,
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
        gst_bin_add_many(GST_BIN(m_pipe), m_source, m_estimator, sink, nullptr);
        require(gst_element_link_many(m_source, m_estimator, sink, nullptr), "Cannot link the test pipeline.");
        auto* caps = gst_caps_new_empty_simple("application/x-rtp");
        gst_app_src_set_caps(GST_APP_SRC(m_source), caps);
        gst_caps_unref(caps);
        m_feedback = gst_element_get_static_pad(m_estimator, "src");
        require(m_feedback != nullptr, "The estimator has no source pad.");
        gst_pad_add_probe(m_feedback, GST_PAD_PROBE_TYPE_BUFFER,
            [](GstPad*, GstPadProbeInfo* info, gpointer self) {
                static_cast<Fixture*>(self)->left(gst_buffer_get_size(GST_PAD_PROBE_INFO_BUFFER(info)));
                return GST_PAD_PROBE_OK;
            }, this, nullptr);
        require(gst_element_set_state(m_pipe, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE,
            "Cannot start the test pipeline.");
    }

    ~Fixture()
    {
        gst_element_set_state(m_pipe, GST_STATE_NULL);
        gst_object_unref(m_feedback);
        gst_object_unref(m_pipe);
        gst_object_unref(m_clock);
    }

    Fixture(const Fixture&) = delete;
    Fixture& operator=(const Fixture&) = delete;

    guint rate() const
    {
        guint value = 0;
        g_object_get(m_estimator, "estimated-bitrate", &value, nullptr);
        return value;
    }

    void set_rate(guint value) { g_object_set(m_estimator, "estimated-bitrate", value, nullptr); }

    // What an RTP payloader gives for one picture: the marker bit is in its last packet.
    void picture(unsigned packets)
    {
        for (unsigned n = 1; n <= packets; ++n) {
            auto* buffer = gst_buffer_new_allocate(nullptr, packet_bytes, nullptr);
            require(buffer != nullptr, "Cannot allocate a packet.");
            gst_buffer_memset(buffer, 0, 0, packet_bytes);
            gst_buffer_memset(buffer, 1, n == packets ? 0x80 : 0, 1);
            require(gst_app_src_push_buffer(GST_APP_SRC(m_source), buffer) == GST_FLOW_OK,
                "The pipeline refused a packet.");
        }
    }

    // Waits until this many packets have left since the last report.
    bool leave(size_t packets)
    {
        const auto deadline = std::chrono::steady_clock::now() + 2s;
        while (std::chrono::steady_clock::now() < deadline) {
            if (std::lock_guard lock(m_mutex); m_left.size() >= packets) return m_left.size() == packets;
            std::this_thread::sleep_for(1ms);
        }
        return false;
    }

    // Reports what has left since the last report, as a line of this speed would deliver it.
    // One in lose_every is lost.
    void report(double line_bps, unsigned lose_every = 0)
    {
        std::vector<Packet> packets;
        {
            std::lock_guard lock(m_mutex);
            packets = std::exchange(m_left, {});
        }
        for (auto& packet : packets) {
            packet.lost = lose_every && ++m_reported % lose_every == 0;
            if (packet.lost) continue;
            m_free = std::max(m_free, packet.departure) + std::uint64_t(packet.size * 8 * 1e9 / line_bps);
            packet.arrival = m_free + remote_origin;
        }
        // The estimator processes the event before appsrc's ordinary upstream
        // event handler. That handler's return value is not a feedback receipt.
        gst_pad_send_event(m_feedback, feedback_event(packets));
    }

    static constexpr unsigned packet_bytes = 1'200;

private:
    GstElement* m_pipe = nullptr;
    GstElement* m_source = nullptr;
    GstElement* m_estimator = nullptr;
    GstPad* m_feedback = nullptr;
    GstClock* m_clock = gst_system_clock_obtain();
    std::mutex m_mutex;
    std::vector<Packet> m_left;
    std::uint64_t m_free = 0;
    unsigned m_reported = 0;
    static constexpr std::uint64_t remote_origin = 100'000 * GST_MSECOND;

    void left(gsize size)
    {
        std::lock_guard lock(m_mutex);
        m_left.push_back({gst_clock_get_time(m_clock), 0, guint(size)});
    }
};

} // namespace

int main(int argc, char** argv)
{
    if (argc < 3) {
        std::fprintf(stderr, "usage: twcc_feedback PLUGIN FACTORY [--describe] [--discover]\n");
        return 2;
    }
    bool describe = false, discover = false;
    for (int i = 3; i < argc; ++i) {
        const std::string_view argument(argv[i]);
        if (argument == "--describe") describe = true;
        else if (argument == "--discover") discover = true;
        else {
            std::fprintf(stderr, "Invalid argument: %s\n", argv[i]);
            return 2;
        }
    }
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
    std::printf("phase,bits_per_second\n");
    const auto trace = [&](const char* phase) { std::printf("%s,%u\n", phase, fixture.rate()); };

    // Nothing is known: ten packets leave, the rest waits for their report.
    fixture.picture(8);
    fixture.picture(20);
    require(fixture.leave(10), "Ten packets did not leave into an unknown line.");
    std::this_thread::sleep_for(100ms);
    require(fixture.leave(10) && !fixture.rate(), "The rest did not wait for the first report.");
    fixture.report(10e6);
    trace("opened");
    const auto opened = fixture.rate();
    require(opened > 2'000'000 && opened <= 10'000'000, "The first report did not show the line.");
    require(fixture.leave(18), "The rest did not leave after the first report.");
    fixture.report(10e6);

    for (int n = 0; n < 10; ++n) {
        std::this_thread::sleep_for(33ms);
        fixture.picture(12);
        require(fixture.leave(12), "A picture did not leave.");
        fixture.report(10e6);
    }
    trace("moving");
    const auto moving = fixture.rate();
    require(moving >= opened && moving > 5'000'000 && moving <= 12'000'000, "Pictures did not raise the value to the line.");

    for (int n = 0; n < 5; ++n) {
        std::this_thread::sleep_for(400ms);
        fixture.picture(1);
        require(fixture.leave(1), "A small picture did not leave.");
        fixture.report(10e6);
    }
    trace("typing");
    require(fixture.rate() == moving, "Light traffic changed the value.");

    for (int n = 0; n < 30; ++n) {
        std::this_thread::sleep_for(33ms);
        fixture.picture(12);
        require(fixture.leave(12), "A picture did not leave.");
        fixture.report(2e6);
    }
    trace("slower_line");
    const auto slower = fixture.rate();
    require(slower < 3'000'000, "The value did not follow a slower line.");

    for (int n = 0; n < 15; ++n) {
        std::this_thread::sleep_for(33ms);
        fixture.picture(3);
        require(fixture.leave(3), "A picture did not leave.");
        fixture.report(100e6, 3);
    }
    trace("loss");
    require(fixture.rate() < slower, "Loss did not lower the value.");

    fixture.set_rate(0);
    trace("opened_again");
    require(!fixture.rate(), "The line did not open again.");
    return 0;
}
