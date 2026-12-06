-- The database behind tests/fixtures/dump. make-dump.sh loads it into a
-- MySQL 8 server and dumps it with mysqlsh, as the backups are made.

SET NAMES utf8mb4;

CREATE DATABASE shop;
USE shop;

-- One row per kind of value mysqlsh escapes or encodes.
CREATE TABLE users (
  id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
  email VARCHAR(190) NOT NULL UNIQUE,
  login VARCHAR(190) NULL,
  name VARCHAR(100) NULL,
  phone VARCHAR(32) NULL,
  pin INT NULL,
  bio TEXT NULL,
  avatar BLOB NULL,
  ip VARBINARY(16) NULL,
  flags BIT(8) NULL,
  loc POINT NULL,
  meta JSON NULL,
  price DECIMAL(10,2) NULL,
  created_at DATETIME(6) NOT NULL,
  seen_at TIMESTAMP NULL,
  KEY idx_name (name)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

INSERT INTO users (email, login, name, phone, pin, bio, avatar, ip, flags, loc, meta, price, created_at, seen_at) VALUES
  ('alice@example.com', 'alice', 'Alice', '+27 82 555 1234', 1234,
   CONCAT('line1', CHAR(10), 'line2', CHAR(9), 'tab\\back', CHAR(13), CHAR(0), CHAR(26)),
   X'00010203FF', INET6_ATON('10.0.0.1'), b'10101010', ST_GeomFromText('POINT(1 2)'),
   '{"a": "b\\"c"}', 12.50, '2024-01-01 10:00:00.123456', '2024-01-01 10:00:00'),
  ('bob@example.com', NULL, NULL, NULL, NULL, '', NULL, NULL, NULL, NULL, NULL, NULL,
   '2024-01-02 10:00:00', NULL),
  ('carol@example.com', 'carol', 'Carol \'C\' O"Neil', '', 0, 'secret: carol@example.com', '', NULL,
   b'0', NULL, '[]', 0, '2024-01-03 10:00:00', NULL),
  ('dave@EXAMPLE.com', 'dave', 'Dävé Ünïcödé', '555', 99, NULL, NULL, INET6_ATON('::1'), NULL,
   NULL, NULL, 1.5, '2024-01-04 10:00:00', '2024-02-01 00:00:00');

-- Big enough for several chunks at bytesPerChunk=128k.
CREATE TABLE orders (
  id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
  user_id INT UNSIGNED NOT NULL,
  note VARCHAR(255),
  total DECIMAL(10,2),
  CONSTRAINT fk_user FOREIGN KEY (user_id) REFERENCES users (id)
) ENGINE=InnoDB;

SET SESSION cte_max_recursion_depth = 100000;
INSERT INTO orders (user_id, note, total)
  WITH RECURSIVE s (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 30000)
  SELECT 1 + (n % 4), CONCAT('order ', n, ' for someone@example.com'), n / 100 FROM s;

CREATE TRIGGER orders_note BEFORE INSERT ON orders
  FOR EACH ROW SET NEW.note = COALESCE(NEW.note, 'none');

-- Partitioned, with a row in every partition.
CREATE TABLE events (
  id INT NOT NULL,
  email VARCHAR(190) NOT NULL,
  PRIMARY KEY (id)
) PARTITION BY RANGE (id) (
  PARTITION p0 VALUES LESS THAN (100),
  PARTITION p1 VALUES LESS THAN (200),
  PARTITION p2 VALUES LESS THAN MAXVALUE
);

INSERT INTO events VALUES (1, 'e1@example.com'), (2, 'e2@example.com'),
  (150, 'e150@example.com'), (250, 'e250@example.com'), (251, 'e251@example.com');

-- A name mysqlsh has to encode in its file names.
CREATE TABLE `odd name` (id INT PRIMARY KEY, v VARCHAR(10));
INSERT INTO `odd name` VALUES (1, 'x'), (2, 'y');

CREATE TABLE nothing (id INT PRIMARY KEY);

CREATE VIEW user_emails AS SELECT id, email FROM users;

DELIMITER //
CREATE PROCEDURE order_count (OUT n INT) BEGIN SELECT COUNT(*) INTO n FROM orders; END//
DELIMITER ;

-- Names its own schema, as a routine may: import --rename-schema rewrites it.
CREATE FUNCTION user_count () RETURNS INT READS SQL DATA
  RETURN (SELECT COUNT(*) FROM shop.users);

ANALYZE TABLE users, orders, events, `odd name`, nothing;
