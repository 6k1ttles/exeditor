-- Reference subset understood by SQLite and ExEditor.
CREATE TABLE main."items" (id INTEGER PRIMARY KEY, "value" TEXT, [note] TEXT);
CREATE TABLE east.`items` (id INTEGER PRIMARY KEY, "value" TEXT, [note] TEXT);
CREATE TABLE east."empty" (id INTEGER PRIMARY KEY, "value" TEXT, [note] TEXT);
INSERT INTO east.`items` ([note], [id]) VALUES
('in east; -- /* and */', 10), (NULL, 20);
INSERT INTO main."items" ([note], [value], [id]) VALUES
('x, y();-- /* */', 'Ёж', 0),
(NULL, 'quote''s', 1),
('quote''s', 'x, y();-- /* */', 2),
('', 'one
two', 3),
('Ёж', '', 4),
('one
two', NULL, 5),
('NULL', 'NULL', 6),
('x, y();-- /* */', 'Ёж', 7),
(NULL, 'quote''s', 8),
('quote''s', 'x, y();-- /* */', 9),
('', 'one
two', 10),
('Ёж', '', 11),
('one
two', NULL, 12),
('NULL', 'NULL', 13),
('x, y();-- /* */', 'Ёж', 14),
(NULL, 'quote''s', 15),
('quote''s', 'x, y();-- /* */', 16),
('', 'one
two', 17),
('Ёж', '', 18),
('one
two', NULL, 19),
('NULL', 'NULL', 20),
('x, y();-- /* */', 'Ёж', 21),
(NULL, 'quote''s', 22),
('quote''s', 'x, y();-- /* */', 23),
('', 'one
two', 24),
('Ёж', '', 25),
('one
two', NULL, 26),
('NULL', 'NULL', 27),
('x, y();-- /* */', 'Ёж', 28),
(NULL, 'quote''s', 29),
('quote''s', 'x, y();-- /* */', 30),
('', 'one
two', 31),
('Ёж', '', 32),
('one
two', NULL, 33),
('NULL', 'NULL', 34),
('x, y();-- /* */', 'Ёж', 35),
(NULL, 'quote''s', 36),
('quote''s', 'x, y();-- /* */', 37),
('', 'one
two', 38),
('Ёж', '', 39),
('one
two', NULL, 40),
('NULL', 'NULL', 41),
('x, y();-- /* */', 'Ёж', 42),
(NULL, 'quote''s', 43),
('quote''s', 'x, y();-- /* */', 44),
('', 'one
two', 45),
('Ёж', '', 46),
('one
two', NULL, 47),
('NULL', 'NULL', 48),
('x, y();-- /* */', 'Ёж', 49),
(NULL, 'quote''s', 50),
('quote''s', 'x, y();-- /* */', 51),
('', 'one
two', 52),
('Ёж', '', 53),
('one
two', NULL, 54),
('NULL', 'NULL', 55),
('x, y();-- /* */', 'Ёж', 56),
(NULL, 'quote''s', 57),
('quote''s', 'x, y();-- /* */', 58),
('', 'one
two', 59),
('Ёж', '', 60),
('one
two', NULL, 61),
('NULL', 'NULL', 62),
('x, y();-- /* */', 'Ёж', 63),
(NULL, 'quote''s', 64),
('quote''s', 'x, y();-- /* */', 65),
('', 'one
two', 66),
('Ёж', '', 67),
('one
two', NULL, 68),
('NULL', 'NULL', 69),
('x, y();-- /* */', 'Ёж', 70),
(NULL, 'quote''s', 71),
('quote''s', 'x, y();-- /* */', 72),
('', 'one
two', 73),
('Ёж', '', 74),
('one
two', NULL, 75),
('NULL', 'NULL', 76),
('x, y();-- /* */', 'Ёж', 77),
(NULL, 'quote''s', 78),
('quote''s', 'x, y();-- /* */', 79),
('', 'one
two', 80),
('Ёж', '', 81),
('one
two', NULL, 82),
('NULL', 'NULL', 83),
('x, y();-- /* */', 'Ёж', 84),
(NULL, 'quote''s', 85),
('quote''s', 'x, y();-- /* */', 86),
('', 'one
two', 87),
('Ёж', '', 88),
('one
two', NULL, 89),
('NULL', 'NULL', 90),
('x, y();-- /* */', 'Ёж', 91),
(NULL, 'quote''s', 92),
('quote''s', 'x, y();-- /* */', 93),
('', 'one
two', 94),
('Ёж', '', 95),
('one
two', NULL, 96),
('NULL', 'NULL', 97),
('x, y();-- /* */', 'Ёж', 98),
(NULL, 'quote''s', 99),
('quote''s', 'x, y();-- /* */', 100),
('', 'one
two', 101),
('Ёж', '', 102),
('one
two', NULL, 103),
('NULL', 'NULL', 104),
('x, y();-- /* */', 'Ёж', 105),
(NULL, 'quote''s', 106),
('quote''s', 'x, y();-- /* */', 107),
('', 'one
two', 108),
('Ёж', '', 109),
('one
two', NULL, 110),
('NULL', 'NULL', 111),
('x, y();-- /* */', 'Ёж', 112),
(NULL, 'quote''s', 113),
('quote''s', 'x, y();-- /* */', 114),
('', 'one
two', 115),
('Ёж', '', 116),
('one
two', NULL, 117),
('NULL', 'NULL', 118),
('x, y();-- /* */', 'Ёж', 119),
(NULL, 'quote''s', 120),
('quote''s', 'x, y();-- /* */', 121),
('', 'one
two', 122),
('Ёж', '', 123),
('one
two', NULL, 124),
('NULL', 'NULL', 125),
('x, y();-- /* */', 'Ёж', 126),
(NULL, 'quote''s', 127),
('quote''s', 'x, y();-- /* */', 128),
('', 'one
two', 129),
('Ёж', '', 130),
('one
two', NULL, 131),
('NULL', 'NULL', 132),
('x, y();-- /* */', 'Ёж', 133),
(NULL, 'quote''s', 134),
('quote''s', 'x, y();-- /* */', 135),
('', 'one
two', 136),
('Ёж', '', 137),
('one
two', NULL, 138),
('NULL', 'NULL', 139),
('x, y();-- /* */', 'Ёж', 140),
(NULL, 'quote''s', 141),
('quote''s', 'x, y();-- /* */', 142),
('', 'one
two', 143),
('Ёж', '', 144),
('one
two', NULL, 145),
('NULL', 'NULL', 146),
('x, y();-- /* */', 'Ёж', 147),
(NULL, 'quote''s', 148),
('quote''s', 'x, y();-- /* */', 149),
('', 'one
two', 150),
('Ёж', '', 151),
('one
two', NULL, 152),
('NULL', 'NULL', 153),
('x, y();-- /* */', 'Ёж', 154),
(NULL, 'quote''s', 155),
('quote''s', 'x, y();-- /* */', 156),
('', 'one
two', 157),
('Ёж', '', 158),
('one
two', NULL, 159),
('NULL', 'NULL', 160),
('x, y();-- /* */', 'Ёж', 161),
(NULL, 'quote''s', 162),
('quote''s', 'x, y();-- /* */', 163),
('', 'one
two', 164),
('Ёж', '', 165),
('one
two', NULL, 166),
('NULL', 'NULL', 167),
('x, y();-- /* */', 'Ёж', 168),
(NULL, 'quote''s', 169),
('quote''s', 'x, y();-- /* */', 170),
('', 'one
two', 171),
('Ёж', '', 172),
('one
two', NULL, 173),
('NULL', 'NULL', 174),
('x, y();-- /* */', 'Ёж', 175),
(NULL, 'quote''s', 176),
('quote''s', 'x, y();-- /* */', 177),
('', 'one
two', 178),
('Ёж', '', 179),
('one
two', NULL, 180),
('NULL', 'NULL', 181),
('x, y();-- /* */', 'Ёж', 182),
(NULL, 'quote''s', 183),
('quote''s', 'x, y();-- /* */', 184),
('', 'one
two', 185),
('Ёж', '', 186),
('one
two', NULL, 187),
('NULL', 'NULL', 188),
('x, y();-- /* */', 'Ёж', 189),
(NULL, 'quote''s', 190),
('quote''s', 'x, y();-- /* */', 191),
('', 'one
two', 192),
('Ёж', '', 193),
('one
two', NULL, 194),
('NULL', 'NULL', 195),
('x, y();-- /* */', 'Ёж', 196),
(NULL, 'quote''s', 197),
('quote''s', 'x, y();-- /* */', 198),
('', 'one
two', 199),
('Ёж', '', 200),
('one
two', NULL, 201),
('NULL', 'NULL', 202),
('x, y();-- /* */', 'Ёж', 203),
(NULL, 'quote''s', 204),
('quote''s', 'x, y();-- /* */', 205),
('', 'one
two', 206),
('Ёж', '', 207),
('one
two', NULL, 208),
('NULL', 'NULL', 209),
('x, y();-- /* */', 'Ёж', 210),
(NULL, 'quote''s', 211),
('quote''s', 'x, y();-- /* */', 212),
('', 'one
two', 213),
('Ёж', '', 214),
('one
two', NULL, 215),
('NULL', 'NULL', 216),
('x, y();-- /* */', 'Ёж', 217),
(NULL, 'quote''s', 218),
('quote''s', 'x, y();-- /* */', 219),
('', 'one
two', 220),
('Ёж', '', 221),
('one
two', NULL, 222),
('NULL', 'NULL', 223),
('x, y();-- /* */', 'Ёж', 224),
(NULL, 'quote''s', 225),
('quote''s', 'x, y();-- /* */', 226),
('', 'one
two', 227),
('Ёж', '', 228),
('one
two', NULL, 229),
('NULL', 'NULL', 230),
('x, y();-- /* */', 'Ёж', 231),
(NULL, 'quote''s', 232),
('quote''s', 'x, y();-- /* */', 233),
('', 'one
two', 234),
('Ёж', '', 235),
('one
two', NULL, 236),
('NULL', 'NULL', 237),
('x, y();-- /* */', 'Ёж', 238),
(NULL, 'quote''s', 239),
('quote''s', 'x, y();-- /* */', 240),
('', 'one
two', 241),
('Ёж', '', 242),
('one
two', NULL, 243),
('NULL', 'NULL', 244),
('x, y();-- /* */', 'Ёж', 245),
(NULL, 'quote''s', 246),
('quote''s', 'x, y();-- /* */', 247),
('', 'one
two', 248),
('Ёж', '', 249),
('one
two', NULL, 250),
('NULL', 'NULL', 251),
('x, y();-- /* */', 'Ёж', 252),
(NULL, 'quote''s', 253),
('quote''s', 'x, y();-- /* */', 254),
('', 'one
two', 255),
('Ёж', '', 256),
('one
two', NULL, 257),
('NULL', 'NULL', 258),
('x, y();-- /* */', 'Ёж', 259),
(NULL, 'quote''s', 260),
('quote''s', 'x, y();-- /* */', 261),
('', 'one
two', 262),
('Ёж', '', 263),
('one
two', NULL, 264),
('NULL', 'NULL', 265),
('x, y();-- /* */', 'Ёж', 266),
(NULL, 'quote''s', 267),
('quote''s', 'x, y();-- /* */', 268),
('', 'one
two', 269),
('Ёж', '', 270),
('one
two', NULL, 271),
('NULL', 'NULL', 272),
('x, y();-- /* */', 'Ёж', 273),
(NULL, 'quote''s', 274),
('quote''s', 'x, y();-- /* */', 275),
('', 'one
two', 276),
('Ёж', '', 277),
('one
two', NULL, 278),
('NULL', 'NULL', 279),
('x, y();-- /* */', 'Ёж', 280),
(NULL, 'quote''s', 281),
('quote''s', 'x, y();-- /* */', 282),
('', 'one
two', 283),
('Ёж', '', 284),
('one
two', NULL, 285),
('NULL', 'NULL', 286),
('x, y();-- /* */', 'Ёж', 287),
(NULL, 'quote''s', 288),
('quote''s', 'x, y();-- /* */', 289),
('', 'one
two', 290),
('Ёж', '', 291),
('one
two', NULL, 292),
('NULL', 'NULL', 293),
('x, y();-- /* */', 'Ёж', 294),
(NULL, 'quote''s', 295),
('quote''s', 'x, y();-- /* */', 296),
('', 'one
two', 297),
('Ёж', '', 298),
('one
two', NULL, 299),
('NULL', 'NULL', 300),
('x, y();-- /* */', 'Ёж', 301),
(NULL, 'quote''s', 302),
('quote''s', 'x, y();-- /* */', 303),
('', 'one
two', 304),
('Ёж', '', 305),
('one
two', NULL, 306),
('NULL', 'NULL', 307),
('x, y();-- /* */', 'Ёж', 308),
(NULL, 'quote''s', 309),
('quote''s', 'x, y();-- /* */', 310),
('', 'one
two', 311),
('Ёж', '', 312),
('one
two', NULL, 313),
('NULL', 'NULL', 314),
('x, y();-- /* */', 'Ёж', 315),
(NULL, 'quote''s', 316),
('quote''s', 'x, y();-- /* */', 317),
('', 'one
two', 318),
('Ёж', '', 319),
('one
two', NULL, 320),
('NULL', 'NULL', 321),
('x, y();-- /* */', 'Ёж', 322),
(NULL, 'quote''s', 323),
('quote''s', 'x, y();-- /* */', 324),
('', 'one
two', 325),
('Ёж', '', 326),
('one
two', NULL, 327),
('NULL', 'NULL', 328),
('x, y();-- /* */', 'Ёж', 329),
(NULL, 'quote''s', 330),
('quote''s', 'x, y();-- /* */', 331),
('', 'one
two', 332),
('Ёж', '', 333),
('one
two', NULL, 334),
('NULL', 'NULL', 335),
('x, y();-- /* */', 'Ёж', 336),
(NULL, 'quote''s', 337),
('quote''s', 'x, y();-- /* */', 338),
('', 'one
two', 339),
('Ёж', '', 340),
('one
two', NULL, 341),
('NULL', 'NULL', 342),
('x, y();-- /* */', 'Ёж', 343),
(NULL, 'quote''s', 344),
('quote''s', 'x, y();-- /* */', 345),
('', 'one
two', 346),
('Ёж', '', 347),
('one
two', NULL, 348),
('NULL', 'NULL', 349),
('x, y();-- /* */', 'Ёж', 350),
(NULL, 'quote''s', 351),
('quote''s', 'x, y();-- /* */', 352),
('', 'one
two', 353),
('Ёж', '', 354),
('one
two', NULL, 355),
('NULL', 'NULL', 356),
('x, y();-- /* */', 'Ёж', 357),
(NULL, 'quote''s', 358),
('quote''s', 'x, y();-- /* */', 359),
('', 'one
two', 360),
('Ёж', '', 361),
('one
two', NULL, 362),
('NULL', 'NULL', 363),
('x, y();-- /* */', 'Ёж', 364),
(NULL, 'quote''s', 365),
('quote''s', 'x, y();-- /* */', 366),
('', 'one
two', 367),
('Ёж', '', 368),
('one
two', NULL, 369),
('NULL', 'NULL', 370),
('x, y();-- /* */', 'Ёж', 371),
(NULL, 'quote''s', 372),
('quote''s', 'x, y();-- /* */', 373),
('', 'one
two', 374),
('Ёж', '', 375),
('one
two', NULL, 376),
('NULL', 'NULL', 377),
('x, y();-- /* */', 'Ёж', 378),
(NULL, 'quote''s', 379),
('quote''s', 'x, y();-- /* */', 380),
('', 'one
two', 381),
('Ёж', '', 382),
('one
two', NULL, 383),
('NULL', 'NULL', 384),
('x, y();-- /* */', 'Ёж', 385),
(NULL, 'quote''s', 386),
('quote''s', 'x, y();-- /* */', 387),
('', 'one
two', 388),
('Ёж', '', 389),
('one
two', NULL, 390),
('NULL', 'NULL', 391),
('x, y();-- /* */', 'Ёж', 392),
(NULL, 'quote''s', 393),
('quote''s', 'x, y();-- /* */', 394),
('', 'one
two', 395),
('Ёж', '', 396),
('one
two', NULL, 397),
('NULL', 'NULL', 398),
('x, y();-- /* */', 'Ёж', 399),
(NULL, 'quote''s', 400),
('quote''s', 'x, y();-- /* */', 401),
('', 'one
two', 402),
('Ёж', '', 403),
('one
two', NULL, 404),
('NULL', 'NULL', 405),
('x, y();-- /* */', 'Ёж', 406),
(NULL, 'quote''s', 407),
('quote''s', 'x, y();-- /* */', 408),
('', 'one
two', 409),
('Ёж', '', 410),
('one
two', NULL, 411),
('NULL', 'NULL', 412),
('x, y();-- /* */', 'Ёж', 413),
(NULL, 'quote''s', 414),
('quote''s', 'x, y();-- /* */', 415),
('', 'one
two', 416),
('Ёж', '', 417),
('one
two', NULL, 418),
('NULL', 'NULL', 419),
('x, y();-- /* */', 'Ёж', 420),
(NULL, 'quote''s', 421),
('quote''s', 'x, y();-- /* */', 422),
('', 'one
two', 423),
('Ёж', '', 424),
('one
two', NULL, 425),
('NULL', 'NULL', 426),
('x, y();-- /* */', 'Ёж', 427),
(NULL, 'quote''s', 428),
('quote''s', 'x, y();-- /* */', 429),
('', 'one
two', 430),
('Ёж', '', 431),
('one
two', NULL, 432),
('NULL', 'NULL', 433),
('x, y();-- /* */', 'Ёж', 434),
(NULL, 'quote''s', 435),
('quote''s', 'x, y();-- /* */', 436),
('', 'one
two', 437),
('Ёж', '', 438),
('one
two', NULL, 439),
('NULL', 'NULL', 440),
('x, y();-- /* */', 'Ёж', 441),
(NULL, 'quote''s', 442),
('quote''s', 'x, y();-- /* */', 443),
('', 'one
two', 444),
('Ёж', '', 445),
('one
two', NULL, 446),
('NULL', 'NULL', 447),
('x, y();-- /* */', 'Ёж', 448),
(NULL, 'quote''s', 449),
('quote''s', 'x, y();-- /* */', 450),
('', 'one
two', 451),
('Ёж', '', 452),
('one
two', NULL, 453),
('NULL', 'NULL', 454),
('x, y();-- /* */', 'Ёж', 455),
(NULL, 'quote''s', 456),
('quote''s', 'x, y();-- /* */', 457),
('', 'one
two', 458),
('Ёж', '', 459),
('one
two', NULL, 460),
('NULL', 'NULL', 461),
('x, y();-- /* */', 'Ёж', 462),
(NULL, 'quote''s', 463),
('quote''s', 'x, y();-- /* */', 464),
('', 'one
two', 465),
('Ёж', '', 466),
('one
two', NULL, 467),
('NULL', 'NULL', 468),
('x, y();-- /* */', 'Ёж', 469),
(NULL, 'quote''s', 470),
('quote''s', 'x, y();-- /* */', 471),
('', 'one
two', 472),
('Ёж', '', 473),
('one
two', NULL, 474),
('NULL', 'NULL', 475),
('x, y();-- /* */', 'Ёж', 476),
(NULL, 'quote''s', 477),
('quote''s', 'x, y();-- /* */', 478),
('', 'one
two', 479),
('Ёж', '', 480),
('one
two', NULL, 481),
('NULL', 'NULL', 482),
('x, y();-- /* */', 'Ёж', 483),
(NULL, 'quote''s', 484),
('quote''s', 'x, y();-- /* */', 485),
('', 'one
two', 486),
('Ёж', '', 487),
('one
two', NULL, 488),
('NULL', 'NULL', 489),
('x, y();-- /* */', 'Ёж', 490),
(NULL, 'quote''s', 491),
('quote''s', 'x, y();-- /* */', 492),
('', 'one
two', 493),
('Ёж', '', 494),
('one
two', NULL, 495),
('NULL', 'NULL', 496),
('x, y();-- /* */', 'Ёж', 497),
(NULL, 'quote''s', 498),
('quote''s', 'x, y();-- /* */', 499),
('', 'one
two', 500),
('Ёж', '', 501),
('one
two', NULL, 502),
('NULL', 'NULL', 503),
('x, y();-- /* */', 'Ёж', 504),
(NULL, 'quote''s', 505),
('quote''s', 'x, y();-- /* */', 506),
('', 'one
two', 507),
('Ёж', '', 508),
('one
two', NULL, 509),
('NULL', 'NULL', 510),
('x, y();-- /* */', 'Ёж', 511),
(NULL, 'quote''s', 512),
('quote''s', 'x, y();-- /* */', 513),
('', 'one
two', 514),
('Ёж', '', 515),
('one
two', NULL, 516),
('NULL', 'NULL', 517),
('x, y();-- /* */', 'Ёж', 518),
(NULL, 'quote''s', 519);
INSERT INTO east.`items` VALUES (30, 'другая таблица', '');
INSERT INTO main."items" ([id], [value]) VALUES (520, 'after'), (521, 'end');
