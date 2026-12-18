using Browsingway.Common.Ipc;
using Dalamud.Bindings.ImGui;
using System.Collections.Concurrent;
using System.Numerics;

namespace Browsingway;

/// <summary>
/// The Servo side of an overlay: it owns its own renderer process (restarted when it crashes),
/// sends resizes and visibility, and shows the UI Servo leaves to the embedder (select popups,
/// JS dialogs). Overlay.cs keeps the upstream Browsingway structure and calls in here.
/// </summary>
internal partial class Overlay
{
	private const int MaxRestarts = 5;
	private static readonly TimeSpan HealthyAfter = TimeSpan.FromSeconds(5);
	private static readonly Vector2 DefaultSize = new(640, 480);
	// The renderer answers a resize with a new FrameBuffer. It does not when the size it ends up
	// with is unchanged or the resize failed, so a resize also counts as answered after a while.
	private static readonly TimeSpan ResizeTimeout = TimeSpan.FromSeconds(2);
	private const int MaxTextureSize = 16384;

	private readonly string _pluginDir;
	private readonly string _storageDir;

	// Renderer events arrive on thread-pool threads and are applied at the start of Render().
	private readonly ConcurrentQueue<Action> _pending = new();

	private int _restartCount;
	private bool _devTools;

	private (int Width, int Height) _sentSize;
	private DateTime _resizeSentAt;
	private bool? _sentVisible;
	private bool? _sentFocus;

	private PendingSelect? _select;
	private PendingDialog? _dialog;

	#region renderer lifecycle

	private void StartRenderer()
	{
		_size = Vector2.Zero;
		_resizing = false;
		_sentSize = default;
		_sentVisible = null;
		_sentFocus = null;
		_captureCursor = true;
		try
		{
			RenderProcess process = new(_overlayConfig.Guid, _pluginDir, _storageDir, _devTools);
			Subscribe(process);
			_renderProcess = process;
			process.Start();
		}
		catch (Exception e)
		{
			Services.PluginLog.Error(e, $"Could not start the renderer for overlay '{_overlayConfig.Name}'");
			_textureRenderException = e;
			_hasRenderError = true;
		}
	}

	/// <summary>
	/// Renderer events are applied on the framework thread, and only while that process is still
	/// the current one: a renderer being replaced keeps talking until it has exited.
	/// </summary>
	private void Subscribe(RenderProcess process)
	{
		Action<T> Current<T>(Action<T> apply) => msg => _pending.Enqueue(() =>
		{
			if (process == _renderProcess) apply(msg);
		});

		process.Rpc.RendererReady += Current<RendererReadyMessage>(_ => Services.PluginLog.Info($"Renderer for '{_overlayConfig.Name}' ready"));
		process.Rpc.FrameBuffer += Current<FrameBufferMessage>(SetTexture);
		process.Rpc.SetCursor += Current<SetCursorMessage>(msg => SetCursor(msg.Cursor));
		process.Rpc.ShowSelect += Current<ShowSelectMessage>(msg => _select = new PendingSelect(msg));
		process.Rpc.ShowDialog += Current<ShowDialogMessage>(msg => _dialog = new PendingDialog(msg));
		process.Rpc.HideControl += Current<HideControlMessage>(msg => HideControl(msg.ControlId));
		process.Rpc.DevTools += Current<DevToolsMessage>(msg => OnDevTools(msg.Port));
		process.Exited += () => Current<RenderProcess>(OnRendererExited)(process);
	}

	private void ApplyRendererEvents()
	{
		while (_pending.TryDequeue(out Action? action))
		{
			action();
		}
	}

	private void StopRenderer()
	{
		_textureHandler?.Dispose();
		_textureHandler = null;
		_select = null;
		_dialog = null;
		_renderProcess?.Dispose();
		_renderProcess = null;
	}

	/// <summary>Restarts the renderer (Reload of a crashed overlay, dev tools).</summary>
	public void Restart()
	{
		StopRenderer();
		_hasRenderError = false;
		_textureRenderException = null;
		_restartCount = 0;
		StartRenderer();
	}

	/// <summary>"Reload" on a crashed overlay starts a fresh renderer.</summary>
	private bool RestartIfFailed()
	{
		if (!_hasRenderError) return false;
		Restart();
		return true;
	}

	private void OnRendererExited(RenderProcess process)
	{
		bool wasHealthy = DateTime.Now - process.StartTime > HealthyAfter;
		_restartCount = wasHealthy ? 1 : _restartCount + 1;
		StopRenderer();
		if (_restartCount > MaxRestarts)
		{
			Services.PluginLog.Error($"Renderer for '{_overlayConfig.Name}' keeps crashing - check the log. Use Reload to try again.");
			_hasRenderError = true;
			return;
		}

		Services.PluginLog.Error($"Renderer for '{_overlayConfig.Name}' exited unexpectedly, restarting (attempt {_restartCount}/{MaxRestarts}).");
		StartRenderer();
	}

	/// <summary>
	/// "Open Dev Tools": Servo's devtools server (Firefox remote protocol) only starts with
	/// the engine, so the renderer is restarted with it enabled the first time.
	/// </summary>
	private void OpenDevTools()
	{
		if (_devTools && _renderProcess is not null)
		{
			_renderProcess.Rpc.Debug();
			return;
		}

		_devTools = true;
		Restart();
	}

	private void OnDevTools(ushort port)
	{
		Services.Chat.Print(
			$"[Browsingway] Dev tools for '{_overlayConfig.Name}' listen on 127.0.0.1:{port}. " +
			"In Firefox open about:debugging, add this address under 'Network Location' and connect.");
	}

	public void Framerate(int framerate) => _renderProcess?.Rpc.Framerate(framerate);

	#endregion

	#region size, visibility and focus

	/// <summary>
	/// Hidden overlays (hidden, out of combat, ...) keep running but stop painting. Ones that
	/// start hidden are still created, at a default size, so their scripts run and they are up
	/// to date when shown.
	/// </summary>
	private void RenderHidden()
	{
		UpdateVisibility(false);
		if (_size == Vector2.Zero && _renderProcess is not null && !_hasRenderError)
		{
			SendNewOverlay(DefaultSize, false);
			_size = DefaultSize;
		}

		RenderDialog();
	}

	private void UpdateVisibility(bool visible)
	{
		if (_size == Vector2.Zero || _sentVisible == visible) return;
		_renderProcess?.Rpc.Visibility(visible);
		_sentVisible = visible;
	}

	private void UpdateFocus()
	{
		if (_sentFocus == _windowFocused) return;
		_renderProcess?.Rpc.Focus(_windowFocused);
		_sentFocus = _windowFocused;
	}

	private void SendNewOverlay(Vector2 size, bool visible)
	{
		_sentSize = RendererSize(size);
		_renderProcess?.Rpc.NewOverlay(new NewOverlayMessage
		{
			Guid = RenderGuid.ToByteArray(),
			Id = _overlayConfig.Name,
			Url = _overlayConfig.Url,
			Width = _sentSize.Width,
			Height = _sentSize.Height,
			Zoom = _overlayConfig.Zoom,
			Framerate = _overlayConfig.Framerate,
			Muted = _overlayConfig.Muted,
			CustomCss = _overlayConfig.CustomCss,
			DpiScale = NativeMethods.DpiScaleForWindow(DxHandler.WindowHandle),
			Visible = visible
		});
		_sentVisible = visible;
		AwaitFrames();
	}

	/// <summary>Sends the size the renderer will actually use, unless it already has it.</summary>
	private void SendResize(Vector2 size)
	{
		(int Width, int Height) rendererSize = RendererSize(size);
		if (rendererSize == _sentSize) return;
		_renderProcess?.Rpc.ResizeOverlay(rendererSize.Width, rendererSize.Height);
		_sentSize = rendererSize;
		AwaitFrames();
	}

	private void AwaitFrames()
	{
		_resizing = true;
		_resizeSentAt = DateTime.Now;
	}

	private bool ResizePending() => _resizing && DateTime.Now - _resizeSentAt < ResizeTimeout;

	/// <summary>The size the renderer will use: whole pixels, clamped like clamp_size in frame.rs.</summary>
	private static (int Width, int Height) RendererSize(Vector2 size) =>
		(Math.Clamp((int)size.X, 1, MaxTextureSize), Math.Clamp((int)size.Y, 1, MaxTextureSize));

	#endregion

	#region select popups and dialogs

	private sealed class PendingSelect(ShowSelectMessage msg)
	{
		public readonly ShowSelectMessage Message = msg;
		public readonly HashSet<int> Selected = new(msg.Selected ?? new List<int>());
		public bool Opened;
	}

	private sealed class PendingDialog(ShowDialogMessage msg)
	{
		public readonly ShowDialogMessage Message = msg;
		public string Value = msg.DefaultValue ?? "";
	}

	private void HideControl(ulong controlId)
	{
		if (_select?.Message.ControlId == controlId) _select = null;
		if (_dialog?.Message.ControlId == controlId) _dialog = null;
	}

	/// <summary>The popup of a &lt;select&gt;, drawn below the element like a browser would.</summary>
	private void RenderSelectPopup()
	{
		if (_select is not { } select || _renderProcess is null)
		{
			return;
		}

		const string popupId = "##browsingway-select";
		ShowSelectMessage msg = select.Message;
		if (!select.Opened)
		{
			select.Opened = true;
			Vector2 origin = ImGui.GetWindowPos() + ImGui.GetWindowContentRegionMin();
			ImGui.SetNextWindowPos(origin + new Vector2(msg.X, msg.Y + msg.Height), ImGuiCond.Always);
			ImGui.SetNextWindowSizeConstraints(new Vector2(Math.Max(msg.Width, 50), 0), new Vector2(9999, 400));
			ImGui.OpenPopup(popupId);
		}

		if (!ImGui.BeginPopup(popupId))
		{
			// Closed by clicking elsewhere / Escape.
			_renderProcess.Rpc.SelectResult(msg.ControlId, null);
			_select = null;
			return;
		}

		foreach (SelectOption option in msg.Options ?? new List<SelectOption>())
		{
			string label = $"{option.Label}##{option.Index}";
			if (option.IsGroup)
			{
				ImGui.TextDisabled(option.Label ?? "");
				continue;
			}

			bool selected = select.Selected.Contains(option.Index);
			if (msg.Multiple)
			{
				if (option.Disabled) ImGui.BeginDisabled();
				if (ImGui.Checkbox(label, ref selected))
				{
					if (selected) select.Selected.Add(option.Index);
					else select.Selected.Remove(option.Index);
				}

				if (option.Disabled) ImGui.EndDisabled();
			}
			else if (ImGui.Selectable(label, selected, option.Disabled ? ImGuiSelectableFlags.Disabled : ImGuiSelectableFlags.None))
			{
				_renderProcess.Rpc.SelectResult(msg.ControlId, new List<int> { option.Index });
				_select = null;
				ImGui.CloseCurrentPopup();
			}
		}

		if (msg.Multiple && ImGui.Button("OK"))
		{
			_renderProcess.Rpc.SelectResult(msg.ControlId, select.Selected.ToList());
			_select = null;
			ImGui.CloseCurrentPopup();
		}

		ImGui.EndPopup();
	}

	/// <summary>alert()/confirm()/prompt(), clearly labelled as coming from the page.</summary>
	private void RenderDialog()
	{
		if (_dialog is not { } dialog || _renderProcess is null)
		{
			return;
		}

		ShowDialogMessage msg = dialog.Message;
		var viewport = ImGui.GetMainViewport();
		ImGui.SetNextWindowPos(viewport.Pos + viewport.Size / 2, ImGuiCond.Appearing, new Vector2(0.5f, 0.5f));
		bool open = true;
		bool? answer = null;
		if (ImGui.Begin($"Overlay '{_overlayConfig.Name}' says###browsingway-dialog-{_overlayConfig.Guid}", ref open,
			    ImGuiWindowFlags.AlwaysAutoResize | ImGuiWindowFlags.NoCollapse | ImGuiWindowFlags.NoSavedSettings))
		{
			ImGui.TextDisabled("Message from the web page:");
			ImGui.PushTextWrapPos(ImGui.GetFontSize() * 30);
			ImGui.TextWrapped(msg.Message ?? "");
			ImGui.PopTextWrapPos();

			if (msg.Kind == DialogKind.Prompt)
			{
				ImGui.InputText("##value", ref dialog.Value, 4096);
			}

			if (ImGui.Button("OK")) answer = true;
			if (msg.Kind != DialogKind.Alert)
			{
				ImGui.SameLine();
				if (ImGui.Button("Cancel")) answer = false;
			}
		}

		ImGui.End();
		if (!open) answer = false;
		if (answer is { } confirmed)
		{
			_renderProcess.Rpc.DialogResult(msg.ControlId, confirmed, msg.Kind == DialogKind.Prompt && confirmed ? dialog.Value : null);
			_dialog = null;
		}
	}

	#endregion
}
