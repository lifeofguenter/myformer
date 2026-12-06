-- MySQLShell dump 2.0.1  Distrib Ver 8.4.10 for Linux on aarch64 - for MySQL 8.4.10 (MySQL Community Server (GPL)), for Linux (aarch64)
--
-- Host: 127.0.0.1    Database: shop    Table: odd name
-- ------------------------------------------------------
-- Server version	8.4.13

--
-- Table structure for table `odd name`
--

/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE IF NOT EXISTS `odd name` (
  `id` int NOT NULL,
  `v` varchar(10) DEFAULT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;
