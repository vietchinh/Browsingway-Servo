using Browsingway.Common;
using Browsingway.Common.Ipc;
using System.Diagnostics;

namespace Browsingway;

/// <summary>
/// One browsingway-renderer.exe (Servo) process, hosting exactly one overlay. Processes are
/// watched through events (pipe EOF / <see cref="Process.Exited"/>), never polled.
/// </summary>
internal sealed class RenderProcess : IDisposable
{
	private readonly Process _process;
	private int _stopping;

	public BrowsingwayRpc Rpc { get; }
	public DateTime StartTime { get; private set; }

	/// <summary>The renderer exited without being asked to (crash). Raised on a thread-pool thread.</summary>
	public event Action? Exited;

	public RenderProcess(Guid overlay, string pluginDir, string storageDir, bool devTools)
	{
		// Unique per instance: a renderer that is still shutting down keeps its pipes open, also
		// across a plugin reload (where a static counter would start over).
		string pipeName = $"browsingway-{Environment.ProcessId}-{overlay:N}-{Guid.NewGuid():N}";
		Rpc = new BrowsingwayRpc(pipeName, overlay);

		RenderParams renderParams = new()
		{
			// CEF only; the schema keeps them required.
			CefAssemblyDir = "",
			CefCacheDir = "",
			DalamudAssemblyDir = "",
			KeepAliveHandleName = "",
			IpcChannelName = pipeName,
			DxgiAdapterLuidLow = DxHandler.AdapterLuid.LowPart,
			DxgiAdapterLuidHigh = DxHandler.AdapterLuid.HighPart,
			ParentPid = Environment.ProcessId, // unused: the renderer notices the plugin going away through the pipes
			Guid = overlay.ToByteArray(),
			StorageDir = storageDir,
			DevTools = devTools
		};

		string rendererDir = Path.Combine(pluginDir, "renderer");
		_process = new Process
		{
			StartInfo = new ProcessStartInfo
			{
				FileName = Path.Combine(rendererDir, "browsingway-renderer.exe"),
				Arguments = RenderParamsSerializer.Serialize(renderParams),
				WorkingDirectory = rendererDir,
				UseShellExecute = false,
				CreateNoWindow = true,
				RedirectStandardOutput = true,
				RedirectStandardError = true
			},
			EnableRaisingEvents = true
		};
		_process.OutputDataReceived += (_, args) => LogLine(args.Data);
		_process.ErrorDataReceived += (_, args) => LogLine(args.Data);
		_process.Exited += (_, _) =>
		{
			if (Volatile.Read(ref _stopping) == 0)
			{
				Exited?.Invoke();
			}
		};
	}

	/// <summary>
	/// Opens the pipes (messages queue until the renderer connects) and starts the process on a
	/// thread-pool thread: creating a process takes milliseconds the game's draw thread should not
	/// spend. A start that fails is reported like a crash, through <see cref="Exited"/>.
	/// </summary>
	public void Start()
	{
		Rpc.Start();
		StartTime = DateTime.Now;
		Task.Run(() =>
		{
			if (Volatile.Read(ref _stopping) != 0)
			{
				return;
			}

			try
			{
				_process.Start();
				_process.BeginOutputReadLine();
				_process.BeginErrorReadLine();
			}
			catch (Exception e)
			{
				Services.PluginLog.Error(e, "Could not start browsingway-renderer.exe");
				Exited?.Invoke();
			}
		});
	}

	/// <summary>
	/// The renderer saves cookies only while shutting down and gives itself 10 s for that
	/// (SHUTDOWN_GRACE in app.rs); it is killed only if it is still running after this.
	/// </summary>
	private const int ShutdownTimeoutMs = 15_000;

	/// <summary>Asks the renderer to shut down (it flushes cookies/localStorage) without blocking the game.</summary>
	public void Dispose()
	{
		if (Interlocked.Exchange(ref _stopping, 1) != 0)
		{
			return;
		}

		Rpc.RemoveOverlay();
		Task.Run(() =>
		{
			try
			{
				if (!_process.HasExited && !_process.WaitForExit(ShutdownTimeoutMs))
				{
					_process.Kill();
				}
			}
			catch (InvalidOperationException) { } // never started
			catch (Exception e) { Services.PluginLog.Warning(e, "Failed to stop render process"); }
			finally
			{
				Rpc.Dispose();
				_process.Dispose();
			}
		});
	}

	/// <summary>The renderer logs "LEVEL target: message" lines to stderr.</summary>
	private static void LogLine(string? line)
	{
		if (string.IsNullOrWhiteSpace(line))
		{
			return;
		}

		int space = line.IndexOf(' ');
		string level = space > 0 ? line[..space] : "";
		string message = line[(space + 1)..];
		switch (level)
		{
			case "ERROR": Services.PluginLog.Error($"[Render] {message}"); break;
			case "WARN": Services.PluginLog.Warning($"[Render] {message}"); break;
			case "INFO": Services.PluginLog.Info($"[Render] {message}"); break;
			default: Services.PluginLog.Debug($"[Render] {line}"); break;
		}
	}
}
