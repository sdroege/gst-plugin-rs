import os

DIRS = [
    'audio',
    'generic',
    'mux',
    'net',
    'text',
    'utils',
    'video',
]

# Plugins whose name is prefixed by 'rs'
RS_PREFIXED = [
    'analytics',
    'audiofx',
    'audioparsers',
    'closedcaption',
    'file',
    'onvif',
    'webp',
    'videofx',
    'webrtc',
    'webrtcbin2',
    'png',
    'tracers',
    'rtp',
    'rtsp',
    'udp',
    'inter',
    'validate',
    'videoparsers',
]

OVERRIDE = {
    'ahead': 'textahead',
    'flavors': 'rsflv',
    'wrap': 'textwrap',
    'accumulate': 'textaccumulate',
    'image': 'imagers',
}


def iterate_plugins():
    for d in DIRS:
        for name in os.listdir(d):
            if name in RS_PREFIXED:
                name = "rs{}".format(name)
            else:
                name = OVERRIDE.get(name, name)
            yield name
