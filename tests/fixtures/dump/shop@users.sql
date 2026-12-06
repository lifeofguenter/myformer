-- MySQLShell dump 2.0.1  Distrib Ver 8.4.10 for Linux on aarch64 - for MySQL 8.4.10 (MySQL Community Server (GPL)), for Linux (aarch64)
--
-- Host: 127.0.0.1    Database: shop    Table: users
-- ------------------------------------------------------
-- Server version	8.4.13

--
-- Table structure for table `users`
--

/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE IF NOT EXISTS `users` (
  `id` int unsigned NOT NULL AUTO_INCREMENT,
  `email` varchar(190) NOT NULL,
  `login` varchar(190) DEFAULT NULL,
  `name` varchar(100) DEFAULT NULL,
  `phone` varchar(32) DEFAULT NULL,
  `pin` int DEFAULT NULL,
  `bio` text,
  `avatar` blob,
  `ip` varbinary(16) DEFAULT NULL,
  `flags` bit(8) DEFAULT NULL,
  `loc` point DEFAULT NULL,
  `meta` json DEFAULT NULL,
  `price` decimal(10,2) DEFAULT NULL,
  `created_at` datetime(6) NOT NULL,
  `seen_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `email` (`email`),
  KEY `idx_name` (`name`)
) ENGINE=InnoDB AUTO_INCREMENT=5 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;
