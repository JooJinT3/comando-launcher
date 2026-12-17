"""Gera icon.ico / icon.png — marca '>' (play) + '_' (cursor) sobre fundo escuro."""
from PIL import Image, ImageDraw

S = 512
R = 112  # raio dos cantos


def rounded_mask(size, radius):
    m = Image.new("L", (size, size), 0)
    ImageDraw.Draw(m).rounded_rectangle([0, 0, size - 1, size - 1], radius=radius, fill=255)
    return m


def make_icon(size):
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    sc = size / S  # escala dos elementos

    # fundo: gradiente sutil escuro (topo levemente mais claro)
    bg = Image.new("RGBA", (size, size))
    px = bg.load()
    for y in range(size):
        t = y / size
        r = int(26 - 10 * t)
        g = int(26 - 10 * t)
        b = int(38 - 12 * t)
        for x in range(size):
            px[x, y] = (r, g, b, 255)
    img.paste(bg, (0, 0), rounded_mask(size, int(R * sc)))

    d = ImageDraw.Draw(img)
    red = (229, 9, 20, 255)
    white = (240, 240, 248, 255)

    # triângulo 'play' (o '>' do prompt) — apontando p/ direita
    cx, cy = 205 * sc, 256 * sc
    tw, th = 150 * sc, 190 * sc  # metade-largura / altura do triângulo
    tri = [(cx - tw * 0.55, cy - th / 2), (cx - tw * 0.55, cy + th / 2), (cx + tw, cy)]
    d.polygon(tri, fill=red)

    # cursor '_' — barra branca à direita, na linha de base
    bx, by = 345 * sc, 300 * sc
    bw, bh = 105 * sc, 34 * sc
    d.rounded_rectangle([bx, by, bx + bw, by + bh], radius=bh / 2, fill=white)

    return img


# PNG mestre 512
make_icon(512).save("icon.png")

# ICO com vários tamanhos (PNG-compressed, suportado desde Vista)
sizes = [256, 128, 64, 48, 32, 24, 16]
imgs = [make_icon(s) for s in sizes]
imgs[0].save("icon.ico", format="ICO", sizes=[(s, s) for s in sizes], append_images=imgs[1:])
print("icon.png e icon.ico gerados")
