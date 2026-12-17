using System.Buffers;
using System.Buffers.Binary;
using System.IO;

namespace Community.PowerToys.Run.Plugin.Furrowly;

/// <summary>Length-prefixed framing: a 4-byte big-endian length, then that many bytes of UTF-8 JSON.</summary>
public static class Frame
{
    /// <summary>Largest request frame the core accepts.</summary>
    public const int MaxRequest = 64 * 1024;

    /// <summary>Largest response frame the core sends.</summary>
    public const int MaxResponse = 8 * 1024 * 1024;

    public static byte[] Encode(byte[] payload)
    {
        var frame = new byte[4 + payload.Length];
        BinaryPrimitives.WriteUInt32BigEndian(frame, (uint)payload.Length);
        payload.CopyTo(frame, 4);
        return frame;
    }

    /// <summary>
    /// Remove the first complete frame from <paramref name="buffer"/> and return its payload, or
    /// return false if more bytes are needed. The length is checked against <paramref name="max"/>
    /// as soon as the header is in, before any payload arrives.
    /// </summary>
    /// <exception cref="InvalidDataException">The length header exceeds <paramref name="max"/>.</exception>
    public static bool TryDecode(ref ReadOnlySequence<byte> buffer, int max, out byte[] payload)
    {
        payload = Array.Empty<byte>();
        if (buffer.Length < 4) return false;

        Span<byte> header = stackalloc byte[4];
        buffer.Slice(0, 4).CopyTo(header);
        var length = BinaryPrimitives.ReadUInt32BigEndian(header);
        if (length > (uint)max) throw new InvalidDataException($"Frame of {length} bytes exceeds the {max} byte limit.");
        if (buffer.Length < 4 + (long)length) return false;

        payload = buffer.Slice(4, length).ToArray();
        buffer = buffer.Slice(4 + (long)length);
        return true;
    }

    public static async Task WriteAsync(Stream stream, byte[] payload, CancellationToken ct)
    {
        await stream.WriteAsync(Encode(payload), ct).ConfigureAwait(false);
        await stream.FlushAsync(ct).ConfigureAwait(false);
    }

    /// <summary>Read exactly one frame. Never buffers more than <paramref name="max"/> + 4 bytes.</summary>
    public static async Task<byte[]> ReadAsync(Stream stream, int max, CancellationToken ct)
    {
        var buf = new byte[8192];
        var n = 0;
        while (true)
        {
            var seq = new ReadOnlySequence<byte>(buf, 0, n);
            if (TryDecode(ref seq, max, out var payload))
            {
                // One request is in flight at a time, so bytes past the frame mean a broken peer.
                if (seq.Length > 0) throw new InvalidDataException("Unexpected bytes after a frame.");
                return payload;
            }
            if (n == buf.Length) Array.Resize(ref buf, (int)Math.Min((long)buf.Length * 2, (long)max + 4));
            var read = await stream.ReadAsync(buf.AsMemory(n), ct).ConfigureAwait(false);
            if (read == 0) throw new EndOfStreamException("The core closed the connection.");
            n += read;
        }
    }
}
