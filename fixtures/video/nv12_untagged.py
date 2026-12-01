"""First-party HD untagged profile; no process execution or candidate-derived oracle.

Operator reuses existing supervised generation/capture. Stored-header and literal
roundtrip MUST pass before old-CPU/candidate-GPU comparison. This module alone
neither launches that integration nor declares decoder/GPU compatibility.
"""
WIDTH, HEIGHT, FRAMES = 64, 578, 2
PTS_NS = (0, 100_000_000)
DURATION_NS = 100_000_000
RGB_TOLERANCE = 3
UV = ((84, 184), (168, 72), (128, 128), (96, 160))
# Frozen pre-candidate oracle46ba; inverse709 -> sRGB -> YUV4448 -> RGB8.
RGB = (((230, 121, 50), (43, 160, 217), (140, 140, 140), (194, 130, 77)),
       ((207, 96, 21), (2, 135, 193), (115, 115, 115), (169, 106, 50)))
COLOR_FIELDS = ('color_space', 'color_transfer', 'color_primaries', 'color_range')


def literal_frame(index):
    if type(index) is not int or index not in (0, 1):
        raise ValueError('exactly two authored frames')
    y = bytes([126 if index == 0 else 103]) * (WIDTH * HEIGHT)
    planes = []
    for channel in (0, 1):
        row = bytes(UV[(x // 8 if index == 0 else 3 - x // 8)][channel]
                    for x in range(WIDTH // 2))
        planes.append(row * (HEIGHT // 2))
    return y + b''.join(planes)


def generation_argv(ffmpeg, raw, output):
    # No color tags/VUI override. Actual header absence is a gate, not an assumption.
    return [str(ffmpeg), '-nostdin', '-v', 'error', '-f', 'rawvideo', '-pixel_format',
            'yuv420p', '-video_size', '64x578', '-framerate', '10', '-i', str(raw),
            '-frames:v', '2', '-vf', 'setsar=1,setparams=field_mode=prog', '-an',
            '-c:v', 'libx264', '-qp', '0', '-pix_fmt', 'yuv420p',
            '-chroma_sample_location', 'left', '-f', 'matroska', '-n', str(output)]


def validate_header(stream):
    expected = {'codec_name': 'h264', 'pix_fmt': 'yuv420p', 'width': WIDTH,
                'height': HEIGHT, 'field_order': 'progressive',
                'sample_aspect_ratio': '1:1', 'chroma_location': 'left'}
    if any(type(stream.get(key)) is not type(value) or stream[key] != value
           for key, value in expected.items()):
        raise ValueError('stored profile not proven')
    if any(stream.get(key) not in (None, 'unknown') for key in COLOR_FIELDS):
        raise ValueError('stored color fields not genuinely untagged')
    if stream.get('side_data_list') not in (None, []):
        raise ValueError('unexpected stored side data')
    if stream.get('tags', {}).get('rotate') is not None:
        raise ValueError('unexpected rotation')


def validate_mixed_tv_header(stream):
    """Separate observed profile: explicit tv plus THREE genuinely missing facts.

    This does not make the original four-missing fixture pass. It validates raw
    evidence without adding/removing tags; old range assumption is not applied.
    """
    expected = {'codec_name': 'h264', 'pix_fmt': 'yuv420p', 'width': WIDTH,
                'height': HEIGHT, 'field_order': 'progressive',
                'sample_aspect_ratio': '1:1', 'chroma_location': 'left',
                'color_range': 'tv'}
    if any(type(stream.get(key)) is not type(value) or stream[key] != value
           for key, value in expected.items()):
        raise ValueError('stored mixed-tv profile not proven')
    if any(stream.get(key) not in (None, 'unknown')
           for key in ('color_space', 'color_transfer', 'color_primaries')):
        raise ValueError('stored three color fields not genuinely missing')
    if stream.get('side_data_list') not in (None, []):
        raise ValueError('unexpected stored side data')
    if stream.get('tags', {}).get('rotate') is not None:
        raise ValueError('unexpected rotation')


def validate_storage(payload):
    if payload != literal_frame(0) + literal_frame(1):
        raise ValueError('lossless all-plane storage roundtrip mismatch')


def check_rgba(payload, frame_index):
    if len(payload) != WIDTH * HEIGHT * 4 or frame_index not in (0, 1):
        raise ValueError('RGBA extent/frame index')
    maximum = 0
    for pixel in range(WIDTH * HEIGHT):
        x = pixel % WIDTH
        patch = x // 16 if frame_index == 0 else 3 - x // 16
        expected = RGB[frame_index][patch]
        at = pixel * 4
        if payload[at + 3] != 255:
            raise ValueError('alpha is not opaque')
        maximum = max(maximum, *(abs(payload[at + c] - expected[c]) for c in range(3)))
    if maximum > RGB_TOLERANCE:
        raise ValueError('independent full-frame RGB oracle mismatch')
    return {'checked_rgb_pixels': WIDTH * HEIGHT, 'checked_alpha_pixels': WIDTH * HEIGHT,
            'max_rgb_error': maximum}
