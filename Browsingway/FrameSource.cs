using Browsingway.Common.Ipc;
using Dalamud.Bindings.ImGui;
using System.IO.MemoryMappedFiles;
using System.Numerics;
using TerraFX.Interop.DirectX;
using TerraFX.Interop.Windows;

namespace Browsingway;

/// <summary>
/// The plugin side of a frame channel (see ToPluginMessages.fbs, FrameBufferMessage): three
/// D3D11 textures the renderer shares by handle, plus a small shared-memory triple buffer
/// saying which one is newest. Consuming a frame is one atomic exchange per game frame;
/// nothing blocks and no pixel is copied.
/// </summary>
internal sealed unsafe class FrameSource : IDisposable
{
	// Frame channel header (ToPluginMessages.fbs; FRAME_* in the renderer's protocol crate).
	private const int HeaderSize = 64;
	private const uint Magic = 0x31465742;
	private const int ReadyOffset = 4;
	private const int SlotsOffset = 8;
	private const int SlotMask = 0xFF;
	private const int Fresh = 0x100;

	private readonly MemoryMappedFile _file;
	private readonly MemoryMappedViewAccessor _view;
	private readonly byte* _base;
	private readonly bool _flipY;
	private readonly List<IntPtr> _textures = new();
	private readonly List<IntPtr> _views = new();
	private int _front = 2;
	private bool _hasFrame;
	private bool _disposed;

	public Vector2 Size { get; }

	public FrameSource(FrameBufferMessage msg)
	{
		Size = new Vector2(msg.Width, msg.Height);
		_flipY = msg.FlipY;
		_file = MemoryMappedFile.OpenExisting(msg.Channel, MemoryMappedFileRights.ReadWrite);
		try
		{
			_view = _file.CreateViewAccessor(0, HeaderSize, MemoryMappedFileAccess.ReadWrite);
			byte* ptr = null;
			_view.SafeMemoryMappedViewHandle.AcquirePointer(ref ptr);
			_base = ptr + _view.PointerOffset;
			if (*(uint*)_base != Magic)
			{
				throw new InvalidDataException($"{msg.Channel} is not a Browsingway frame channel");
			}

			int slots = *(int*)(_base + SlotsOffset);
			if (msg.TextureHandles.Count != slots)
			{
				throw new InvalidDataException($"{msg.TextureHandles.Count} texture handles for {slots} slots");
			}

			OpenTextures(msg.TextureHandles);
		}
		catch
		{
			Dispose();
			throw;
		}
	}

	/// <summary>Draws the newest frame at its native size (an empty area until the first frame).</summary>
	public void Render()
	{
		TryTakeFresh();
		if (_hasFrame && _front < _views.Count)
		{
			Vector2 uv0 = _flipY ? new Vector2(0, 1) : Vector2.Zero;
			Vector2 uv1 = _flipY ? new Vector2(1, 0) : Vector2.One;
			ImGui.Image(new ImTextureID(_views[_front]), Size, uv0, uv1);
		}
		else
		{
			ImGui.Dummy(Size);
		}
	}

	public void Dispose()
	{
		if (_disposed)
		{
			return;
		}

		_disposed = true;
		foreach (IntPtr view in _views) { ((ID3D11ShaderResourceView*)view)->Release(); }
		foreach (IntPtr texture in _textures) { ((ID3D11Texture2D*)texture)->Release(); }
		_views.Clear();
		_textures.Clear();
		if (_view != null)
		{
			if (_base != null) { _view.SafeMemoryMappedViewHandle.ReleasePointer(); }
			_view.Dispose();
		}

		_file.Dispose();
	}

	/// <summary>Takes the newest published slot, if any (lock-free triple buffer).</summary>
	private void TryTakeFresh()
	{
		int* ready = (int*)(_base + ReadyOffset);
		if ((Volatile.Read(ref *ready) & Fresh) == 0)
		{
			return;
		}

		_front = Interlocked.Exchange(ref *ready, _front) & SlotMask;
		_hasFrame = true;
	}

	private void OpenTextures(IList<ulong> handles)
	{
		ID3D11Device* device = DxHandler.Device;
		if (device == null)
		{
			throw new InvalidOperationException("The game's D3D11 device is not available");
		}

		Guid texture2DGuid = typeof(ID3D11Texture2D).GUID;
		foreach (ulong handle in handles)
		{
			void* texture;
			HRESULT hr = device->OpenSharedResource((HANDLE)(nint)handle, &texture2DGuid, &texture);
			if (hr.FAILED)
			{
				throw new Exception($"Could not open shared texture: {hr}");
			}

			_textures.Add((IntPtr)texture);
			_views.Add((IntPtr)CreateView(device, (ID3D11Texture2D*)texture));
		}
	}

	private static ID3D11ShaderResourceView* CreateView(ID3D11Device* device, ID3D11Texture2D* texture)
	{
		D3D11_TEXTURE2D_DESC desc;
		texture->GetDesc(&desc);
		D3D11_SHADER_RESOURCE_VIEW_DESC srvDesc = new()
		{
			Format = desc.Format,
			ViewDimension = D3D_SRV_DIMENSION.D3D_SRV_DIMENSION_TEXTURE2D,
			Texture2D = new D3D11_TEX2D_SRV { MostDetailedMip = 0, MipLevels = desc.MipLevels }
		};
		ID3D11ShaderResourceView* view;
		HRESULT hr = device->CreateShaderResourceView((ID3D11Resource*)texture, &srvDesc, &view);
		if (hr.FAILED)
		{
			throw new Exception($"Could not create shader resource view: {hr}");
		}

		return view;
	}
}
