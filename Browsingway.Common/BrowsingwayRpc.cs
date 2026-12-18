using Browsingway.Common.Ipc;
using System;
using System.Collections.Generic;

namespace Browsingway.Common;

/// <summary>Typed messages between the plugin and one renderer process (one overlay).</summary>
public class BrowsingwayRpc(string name, Guid overlay) : IpcBase(name)
{
	private readonly byte[] _guid = overlay.ToByteArray();

	// calls from the renderer (raised on a thread-pool thread)
	public event Action<RendererReadyMessage>? RendererReady;
	public event Action<FrameBufferMessage>? FrameBuffer;
	public event Action<SetCursorMessage>? SetCursor;
	public event Action<ShowSelectMessage>? ShowSelect;
	public event Action<ShowDialogMessage>? ShowDialog;
	public event Action<HideControlMessage>? HideControl;
	public event Action<DevToolsMessage>? DevTools;

	// calls to the renderer
	public void NewOverlay(NewOverlayMessage msg)
	{
		msg.Guid = _guid;
		SendCall(new RpcCall { NewOverlay = msg });
	}

	public void Navigate(string url) => SendCall(new RpcCall { Navigate = new NavigateMessage { Guid = _guid, Url = url } });

	public void ResizeOverlay(int width, int height) =>
		SendCall(new RpcCall { ResizeOverlay = new ResizeOverlayMessage { Guid = _guid, Width = width, Height = height } });

	public void InjectUserCss(string css) => SendCall(new RpcCall { InjectUserCss = new InjectUserCssMessage { Guid = _guid, Css = css } });

	public void Zoom(float zoom) => SendCall(new RpcCall { Zoom = new ZoomMessage { Guid = _guid, Zoom = zoom } });

	public void Mute(bool mute) => SendCall(new RpcCall { Mute = new MuteMessage { Guid = _guid, Mute = mute } });

	public void Debug() => SendCall(new RpcCall { Debug = new DebugMessage { Guid = _guid } });

	public void RemoveOverlay() => SendCall(new RpcCall { RemoveOverlay = new RemoveOverlayMessage { Guid = _guid } });

	public void MouseButton(MouseButtonMessage msg)
	{
		msg.Guid = _guid;
		SendCall(new RpcCall { MouseButton = msg });
	}

	public void KeyEvent(int msg, int wParam, int lParam) =>
		SendCall(new RpcCall { KeyEvent = new KeyEventMessage { Guid = _guid, Msg = msg, WParam = wParam, LParam = lParam } });

	public void Framerate(int framerate) => SendCall(new RpcCall { Framerate = new FramerateMessage { Guid = _guid, Framerate = framerate } });

	public void Visibility(bool visible) => SendCall(new RpcCall { Visibility = new VisibilityMessage { Guid = _guid, Visible = visible } });

	public void Focus(bool focused) => SendCall(new RpcCall { Focus = new FocusMessage { Guid = _guid, Focused = focused } });

	public void SelectResult(ulong controlId, IList<int>? selected) =>
		SendCall(new RpcCall
		{
			SelectResult = new SelectResultMessage { Guid = _guid, ControlId = controlId, Selected = selected, Submitted = selected is not null }
		});

	public void DialogResult(ulong controlId, bool confirmed, string? value) =>
		SendCall(new RpcCall
		{
			DialogResult = new DialogResultMessage { Guid = _guid, ControlId = controlId, Confirmed = confirmed, Value = value }
		});

	protected override void HandleCall(RpcCall call)
	{
		switch (call)
		{
			case { RendererReady: not null }:
				RendererReady?.Invoke(call.RendererReady);
				break;
			case { FrameBuffer: not null }:
				FrameBuffer?.Invoke(call.FrameBuffer);
				break;
			case { SetCursor: not null }:
				SetCursor?.Invoke(call.SetCursor);
				break;
			case { ShowSelect: not null }:
				ShowSelect?.Invoke(call.ShowSelect);
				break;
			case { ShowDialog: not null }:
				ShowDialog?.Invoke(call.ShowDialog);
				break;
			case { HideControl: not null }:
				HideControl?.Invoke(call.HideControl);
				break;
			case { DevTools: not null }:
				DevTools?.Invoke(call.DevTools);
				break;
		}
	}
}
