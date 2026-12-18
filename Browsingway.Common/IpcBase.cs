using Browsingway.Common.Ipc;
using FlatSharp;
using System;
using System.Buffers.Binary;
using System.IO;
using System.IO.Pipes;
using System.Threading;
using System.Threading.Channels;
using System.Threading.Tasks;

namespace Browsingway.Common;

/// <summary>
/// Plugin side of the renderer connection: two byte-mode named pipes (one per direction),
/// each carrying length-prefixed (u32 little-endian) FlatBuffers of <see cref="RpcCall"/>.
/// The plugin owns the pipe servers; the renderer opens them as plain files. When the
/// renderer exits, the read loop ends and <see cref="Disconnected"/> fires; when the game
/// exits, the renderer sees a broken pipe and exits too.
/// </summary>
public class IpcBase : IDisposable
{
	private const int MaxMessageSize = 64 * 1024 * 1024;

	private readonly NamedPipeServerStream _toRenderer;
	private readonly NamedPipeServerStream _fromRenderer;
	private readonly Channel<byte[]> _outgoing = Channel.CreateUnbounded<byte[]>(new UnboundedChannelOptions { SingleReader = true });
	private readonly CancellationTokenSource _cancel = new();
	private int _disposed;

	/// <summary>Full path the renderer reads from (<c>\\.\pipe\...</c>).</summary>
	public string PipeToRenderer { get; }

	/// <summary>Full path the renderer writes to.</summary>
	public string PipeToPlugin { get; }

	/// <summary>The renderer closed its end (it exited or crashed). Raised on a thread-pool thread.</summary>
	public event Action? Disconnected;

	protected IpcBase(string name)
	{
		_toRenderer = new NamedPipeServerStream($"{name}-in", PipeDirection.Out, 1, PipeTransmissionMode.Byte, PipeOptions.Asynchronous);
		_fromRenderer = new NamedPipeServerStream($"{name}-out", PipeDirection.In, 1, PipeTransmissionMode.Byte, PipeOptions.Asynchronous);
		PipeToRenderer = $@"\\.\pipe\{name}-in";
		PipeToPlugin = $@"\\.\pipe\{name}-out";
	}

	/// <summary>Starts accepting the renderer; messages sent before it connects are queued.</summary>
	public void Start()
	{
		_ = Task.Run(WriteLoop);
		_ = Task.Run(ReadLoop);
	}

	protected void SendCall(RpcCall call)
	{
		byte[] body = new byte[RpcCall.Serializer.GetMaxSize(call)];
		int length = RpcCall.Serializer.Write(body, call);
		byte[] frame = new byte[length + 4];
		BinaryPrimitives.WriteInt32LittleEndian(frame, length);
		Buffer.BlockCopy(body, 0, frame, 4, length);
		_outgoing.Writer.TryWrite(frame);
	}

	protected virtual void HandleCall(RpcCall call)
	{
	}

	private async Task WriteLoop()
	{
		try
		{
			await _toRenderer.WaitForConnectionAsync(_cancel.Token);
			await foreach (byte[] frame in _outgoing.Reader.ReadAllAsync(_cancel.Token))
			{
				await _toRenderer.WriteAsync(frame, _cancel.Token);
				await _toRenderer.FlushAsync(_cancel.Token);
			}
		}
		catch (OperationCanceledException) { }
		catch (ObjectDisposedException) { }
		catch (IOException) { } // renderer went away; the read loop reports it
	}

	private async Task ReadLoop()
	{
		try
		{
			await _fromRenderer.WaitForConnectionAsync(_cancel.Token);
			byte[] header = new byte[4];
			while (true)
			{
				await _fromRenderer.ReadExactlyAsync(header, _cancel.Token);
				int length = BinaryPrimitives.ReadInt32LittleEndian(header);
				if (length < 0 || length > MaxMessageSize)
				{
					throw new InvalidDataException($"invalid message length {length}");
				}

				byte[] body = new byte[length];
				await _fromRenderer.ReadExactlyAsync(body, _cancel.Token);
				HandleCall(RpcCall.Serializer.Parse(body));
			}
		}
		catch (OperationCanceledException) { return; }
		catch (ObjectDisposedException) { return; }
		catch (EndOfStreamException) { }
		catch (IOException) { }
		catch (InvalidDataException) { }

		if (Volatile.Read(ref _disposed) == 0)
		{
			Disconnected?.Invoke();
		}
	}

	public void Dispose()
	{
		if (Interlocked.Exchange(ref _disposed, 1) != 0)
		{
			return;
		}

		_outgoing.Writer.TryComplete();
		_cancel.Cancel();
		_toRenderer.Dispose();
		_fromRenderer.Dispose();
		_cancel.Dispose();
		GC.SuppressFinalize(this);
	}
}
