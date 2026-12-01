"""Fixed B3 numeric oracle with no FFmpeg or filter dependency."""
import math

TOLERANCE = 3
RGB_PATCHES = ((0, 0, 0), (255, 255, 255), (128, 128, 128), (64, 128, 192))
YUV_PATCH = (126, 84, 184)
PRIMARY_PATCH = (103, 96, 212)
SMPTE_C_TO_709 = ((.939542064, .050181357, .010276579),
                  (.017772223, .965792862, .016434914),
                  (-.001621600, -.004369750, 1.005991350))
LOCKED_MATRIX = {('smpte170m', False): (217, 100, 39), ('smpte170m', True): (205, 101, 48),
                 ('bt709', False): (228, 108, 35), ('bt709', True): (214, 108, 44)}
LOCKED_DEFAULTS = {('smpte170m', False): (217, 116, 54), ('smpte170m', True): (205, 117, 63),
                   ('bt709', False): (231, 121, 51), ('bt709', True): (219, 121, 60)}


def quantize(value):
    return math.floor(255 * max(0, min(1, value)) + .5)


def inverse(value, transfer):
    if transfer == 'iec61966-2-1':
        return value / 12.92 if value <= .04045 else ((value + .055) / 1.055)**2.4
    return value / 4.5 if value < .081 else ((value + .099) / 1.099)**(1 / .45)


def expected_rgb(yuv, matrix, full, transfer='iec61966-2-1', primaries='bt709'):
    y, cb, cr = yuv
    y = y / 255 if full else (y - 16) / 219
    cb, cr = ((cb - 128) / (255 if full else 224), (cr - 128) / (255 if full else 224))
    kr, kb = (.299, .114) if matrix == 'smpte170m' else (.2126, .0722)
    kg = 1 - kr - kb
    encoded = (y + 2 * (1 - kr) * cr,
               y - 2 * kb * (1 - kb) * cb / kg - 2 * kr * (1 - kr) * cr / kg,
               y + 2 * (1 - kb) * cb)
    if transfer == 'iec61966-2-1' and primaries == 'bt709':
        return tuple(quantize(v) for v in encoded)
    linear = tuple(inverse(value, transfer) for value in encoded)
    if primaries == 'smpte170m':
        linear = tuple(sum(coefficient * value for coefficient, value in zip(row, linear)) for row in SMPTE_C_TO_709)
    srgb = tuple(12.92 * value if value <= .0031308 else 1.055 * value**(1 / 2.4) - .055 for value in linear)
    return tuple(quantize(value) for value in srgb)


def cases():
    result = []
    for tagged in (True, False):
        result.append({'id': 'rgb-tagged' if tagged else 'rgb-untagged', 'height': 16, 'pix_fmt': 'rgb24',
                       'patches': RGB_PATCHES, 'expected': RGB_PATCHES, 'family': 'rgb', 'tagged': tagged,
                       'matrix': 'gbr', 'range': 'pc', 'transfer': 'iec61966-2-1', 'primaries': 'bt709'})
    for matrix in ('smpte170m', 'bt709'):
        for full in (False, True):
            patches = (YUV_PATCH, (0 if full else 16, 128, 128),
                       (255 if full else 235, 128, 128), (128 if full else 126, 128, 128))
            result.append({'id': f'matrix-{matrix}-' + ('full' if full else 'limited'),
                           'height': 16, 'pix_fmt': 'yuv444p', 'patches': patches,
                           'expected': tuple(expected_rgb(p, matrix, full) for p in patches),
                           'family': 'matrix', 'tagged': True, 'matrix': matrix,
                           'range': 'pc' if full else 'tv', 'transfer': 'iec61966-2-1', 'primaries': 'bt709'})
    for height, standard in ((576, 'smpte170m'), (578, 'bt709')):
        for full in (False, True):
            for tagged in (True, False):
                patches = (YUV_PATCH, PRIMARY_PATCH, (0 if full else 16, 128, 128), (128 if full else 126, 128, 128))
                result.append({'id': f'default-{height}-' + ('full-' if full else 'limited-') + ('tagged' if tagged else 'untagged'),
                               'height': height, 'pix_fmt': 'yuvj444p' if full and not tagged else 'yuv444p',
                               'patches': patches, 'expected': tuple(expected_rgb(p, standard, full, standard, standard) for p in patches),
                               'family': 'defaults', 'tagged': tagged, 'matrix': standard,
                               'range': 'pc' if full else 'tv', 'transfer': standard, 'primaries': standard})
    return result
