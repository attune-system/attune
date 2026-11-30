import axios, { type AxiosInstance } from "axios";
import { configureApiAuthentication } from "./api-authentication";

const API_BASE_URL = import.meta.env.VITE_API_BASE_URL || "";

// Create axios instance
export const apiClient: AxiosInstance = axios.create({
  baseURL: API_BASE_URL,
  timeout: 30000,
  headers: {
    "Content-Type": "application/json",
  },
});

configureApiAuthentication(apiClient);
