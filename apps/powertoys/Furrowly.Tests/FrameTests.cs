using System.IO;
using System.Buffers;
using Community.PowerToys.Run.Plugin.Furrowly;

namespace Furrowly.Tests;

public class FrameTests
{
    private sealed class Segment : ReadOnlySequenceSegment<byte>
    {
        public Segment(ReadOnlyMemory<byte> memory) => Memory = memory;

        public Segment Append(ReadOnlyMemory<byte> memory)
        {
            var next = new Segment(memory) { RunningIndex = RunningIndex + Memory.Length };
            Next = next;
            return next;
        }
    }

    private static ReadOnlySequence<byte> Chunked(byte[] data, int size)
    {
        if (data.Length == 0) return ReadOnlySequence<byte>.Empty;
        Segment? first = null, last = null;
        for (var i = 0; i < data.Length; i += size)
        {
            var part = data.AsMemory(i, Math.Min(size, data.Length - i));
            last = last is null ? first = new Segment(part) : last.Append(part);
        }
        return new ReadOnlySequence<byte>(first!, 0, last!, last!.Memory.Length);
    }

    [Fact]
    public void Frame_RoundTripsAcrossChunks()
    {
        var payload = Fixtures.Bytes("search.response.json");
        var encoded = Frame.Encode(payload);
        Assert.Equal(payload.Length + 4, encoded.Length);

        // Every strict prefix needs more bytes; the whole frame decodes, split into 3-byte chunks.
        for (var cut = 0; cut < encoded.Length; cut++)
        {
            var partial = Chunked(encoded[..cut], 3);
            Assert.False(Frame.TryDecode(ref partial, Frame.MaxResponse, out _));
        }
        var whole = Chunked(encoded, 3);
        Assert.True(Frame.TryDecode(ref whole, Frame.MaxResponse, out var decoded));
        Assert.Equal(payload, decoded);
        Assert.Equal(0, whole.Length);
    }

    [Fact]
    public void Frame_LeavesTheNextFrameInTheBuffer()
    {
        var both = Frame.Encode([1, 2]).Concat(Frame.Encode([3])).ToArray();
        var seq = Chunked(both, 2);
        Assert.True(Frame.TryDecode(ref seq, 16, out var first));
        Assert.Equal(new byte[] { 1, 2 }, first);
        Assert.True(Frame.TryDecode(ref seq, 16, out var second));
        Assert.Equal(new byte[] { 3 }, second);
    }

    [Fact]
    public void Frame_RejectsOver8MiB()
    {
        // Rejected from the header alone, before any payload arrives.
        var over = new byte[] { 0x00, 0x80, 0x00, 0x01 }; // 8 MiB + 1
        Assert.Throws<InvalidDataException>(() =>
        {
            var seq = new ReadOnlySequence<byte>(over);
            Frame.TryDecode(ref seq, Frame.MaxResponse, out _);
        });

        var exactly = new byte[] { 0x00, 0x80, 0x00, 0x00 }; // 8 MiB: allowed, waiting for the payload
        var ok = new ReadOnlySequence<byte>(exactly);
        Assert.False(Frame.TryDecode(ref ok, Frame.MaxResponse, out _));
    }

    [Fact]
    public async Task Frame_ReadAsyncRejectsOversizedHeader()
    {
        var stream = new MemoryStream(new byte[] { 0x00, 0x01, 0x00, 0x01 }); // 64 KiB + 1
        await Assert.ThrowsAsync<InvalidDataException>(() => Frame.ReadAsync(stream, Frame.MaxRequest, default));
    }
}
