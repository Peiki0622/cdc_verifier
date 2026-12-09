// Top-level 4x4 AMBA AXI4-Lite Asynchronous Crossbar (`axi4l_async_xbar_4x4`).
// Connects 4 independent upstream subordinate clock domains (`s_aclk[3:0]`)
// to 4 independent downstream manager clock domains (`m_aclk[3:0]`) via
// 64 dedicated dual-clock Gray-code asynchronous FIFOs (16 AR, 16 AW+W, 16 R, 16 B).

module axi4l_async_xbar_4x4 #(
    parameter integer             ADDR_W       = 32,
    parameter integer             DATA_W       = 32,
    parameter [ADDR_W-1:0]        S0_BASE_ADDR = 32'h0000_0000,
    parameter [ADDR_W-1:0]        S0_ADDR_MASK = 32'hFFFF_0000,
    parameter [ADDR_W-1:0]        S1_BASE_ADDR = 32'h1000_0000,
    parameter [ADDR_W-1:0]        S1_ADDR_MASK = 32'hFFFF_0000,
    parameter [ADDR_W-1:0]        S2_BASE_ADDR = 32'h2000_0000,
    parameter [ADDR_W-1:0]        S2_ADDR_MASK = 32'hFFFC_0000,
    parameter [ADDR_W-1:0]        S3_BASE_ADDR = 32'h4000_0000,
    parameter [ADDR_W-1:0]        S3_ADDR_MASK = 32'hFFF0_0000
) (
    input  logic [3:0]                  s_aclk,
    input  logic [3:0]                  s_aresetn,
    input  logic [3:0]                  m_aclk,
    input  logic [3:0]                  m_aresetn,

    input  logic [4*ADDR_W-1:0]         s_axil_awaddr,
    input  logic [4*3-1:0]              s_axil_awprot,
    input  logic [4*4-1:0]              s_axil_awqos,
    input  logic [3:0]                  s_axil_awvalid,
    output logic [3:0]                  s_axil_awready,

    input  logic [4*DATA_W-1:0]         s_axil_wdata,
    input  logic [4*(DATA_W/8)-1:0]     s_axil_wstrb,
    input  logic [3:0]                  s_axil_wvalid,
    output logic [3:0]                  s_axil_wready,

    output logic [4*2-1:0]              s_axil_bresp,
    output logic [3:0]                  s_axil_bvalid,
    input  logic [3:0]                  s_axil_bready,

    input  logic [4*ADDR_W-1:0]         s_axil_araddr,
    input  logic [4*3-1:0]              s_axil_arprot,
    input  logic [4*4-1:0]              s_axil_arqos,
    input  logic [3:0]                  s_axil_arvalid,
    output logic [3:0]                  s_axil_arready,

    output logic [4*DATA_W-1:0]         s_axil_rdata,
    output logic [4*2-1:0]              s_axil_rresp,
    output logic [3:0]                  s_axil_rvalid,
    input  logic [3:0]                  s_axil_rready,

    output logic [4*ADDR_W-1:0]         m_axil_awaddr,
    output logic [4*3-1:0]              m_axil_awprot,
    output logic [4*4-1:0]              m_axil_awqos,
    output logic [3:0]                  m_axil_awvalid,
    input  logic [3:0]                  m_axil_awready,

    output logic [4*DATA_W-1:0]         m_axil_wdata,
    output logic [4*(DATA_W/8)-1:0]     m_axil_wstrb,
    output logic [3:0]                  m_axil_wvalid,
    input  logic [3:0]                  m_axil_wready,

    input  logic [4*2-1:0]              m_axil_bresp,
    input  logic [3:0]                  m_axil_bvalid,
    output logic [3:0]                  m_axil_bready,

    output logic [4*ADDR_W-1:0]         m_axil_araddr,
    output logic [4*3-1:0]              m_axil_arprot,
    output logic [4*4-1:0]              m_axil_arqos,
    output logic [3:0]                  m_axil_arvalid,
    input  logic [3:0]                  m_axil_arready,

    input  logic [4*DATA_W-1:0]         m_axil_rdata,
    input  logic [4*2-1:0]              m_axil_rresp,
    input  logic [3:0]                  m_axil_rvalid,
    output logic [3:0]                  m_axil_rready
);
    localparam integer STRB_W   = DATA_W / 8;
    localparam integer AR_PKT_W = ADDR_W + 7;
    localparam integer WR_PKT_W = DATA_W + STRB_W + AR_PKT_W;
    localparam integer R_PKT_W  = DATA_W + 2;
    localparam integer B_PKT_W  = 2;

    // Matrix interconnect signals indexed by [i*4 + j] (Initiator i <-> Target j)
    logic [15:0]            ar_wr_valid, ar_wr_ready, ar_rd_valid, ar_rd_ready;
    logic [16*AR_PKT_W-1:0] ar_wr_data,  ar_rd_data;

    logic [15:0]            wr_wr_valid, wr_wr_ready, wr_rd_valid, wr_rd_ready;
    logic [16*WR_PKT_W-1:0] wr_wr_data,  wr_rd_data;

    logic [15:0]            r_wr_valid,  r_wr_ready,  r_rd_valid,  r_rd_ready;
    logic [16*R_PKT_W-1:0]  r_wr_data,   r_rd_data;

    logic [15:0]            b_wr_valid,  b_wr_ready,  b_rd_valid,  b_rd_ready;
    logic [16*B_PKT_W-1:0]  b_wr_data,   b_rd_data;

    genvar gi, gj;
    generate
        // -------------------------------------------------------------------
        // 4 Upstream Initiator Frontends (i = 0..3)
        // -------------------------------------------------------------------
        for (gi = 0; gi < 4; gi = gi + 1) begin : gen_init
            wire [3:0]            fe_ar_wr_valid;
            wire [3:0]            fe_ar_wr_ready;
            wire [4*AR_PKT_W-1:0] fe_ar_wr_data;

            wire [3:0]            fe_wr_wr_valid;
            wire [3:0]            fe_wr_wr_ready;
            wire [4*WR_PKT_W-1:0] fe_wr_wr_data;

            wire [3:0]            fe_r_rd_valid;
            wire [3:0]            fe_r_rd_ready;
            wire [4*R_PKT_W-1:0]  fe_r_rd_data;

            wire [3:0]            fe_b_rd_valid;
            wire [3:0]            fe_b_rd_ready;
            wire [4*B_PKT_W-1:0]  fe_b_rd_data;

            for (gj = 0; gj < 4; gj = gj + 1) begin : gen_map_i
                assign ar_wr_valid[gi*4 + gj]                         = fe_ar_wr_valid[gj];
                assign fe_ar_wr_ready[gj]                             = ar_wr_ready[gi*4 + gj];
                assign ar_wr_data[(gi*4 + gj)*AR_PKT_W +: AR_PKT_W]   = fe_ar_wr_data[gj*AR_PKT_W +: AR_PKT_W];

                assign wr_wr_valid[gi*4 + gj]                         = fe_wr_wr_valid[gj];
                assign fe_wr_wr_ready[gj]                             = wr_wr_ready[gi*4 + gj];
                assign wr_wr_data[(gi*4 + gj)*WR_PKT_W +: WR_PKT_W]   = fe_wr_wr_data[gj*WR_PKT_W +: WR_PKT_W];

                assign fe_r_rd_valid[gj]                              = r_rd_valid[gi*4 + gj];
                assign r_rd_ready[gi*4 + gj]                          = fe_r_rd_ready[gj];
                assign fe_r_rd_data[gj*R_PKT_W +: R_PKT_W]            = r_rd_data[(gi*4 + gj)*R_PKT_W +: R_PKT_W];

                assign fe_b_rd_valid[gj]                              = b_rd_valid[gi*4 + gj];
                assign b_rd_ready[gi*4 + gj]                          = fe_b_rd_ready[gj];
                assign fe_b_rd_data[gj*B_PKT_W +: B_PKT_W]            = b_rd_data[(gi*4 + gj)*B_PKT_W +: B_PKT_W];
            end

            axil_xbar_initiator_fe #(
                .ADDR_W       (ADDR_W),
                .DATA_W       (DATA_W),
                .S0_BASE_ADDR (S0_BASE_ADDR),
                .S0_ADDR_MASK (S0_ADDR_MASK),
                .S1_BASE_ADDR (S1_BASE_ADDR),
                .S1_ADDR_MASK (S1_ADDR_MASK),
                .S2_BASE_ADDR (S2_BASE_ADDR),
                .S2_ADDR_MASK (S2_ADDR_MASK),
                .S3_BASE_ADDR (S3_BASE_ADDR),
                .S3_ADDR_MASK (S3_ADDR_MASK)
            ) u_fe (
                .clk             (s_aclk[gi]),
                .rst_n           (s_aresetn[gi]),
                .s_axil_awaddr   (s_axil_awaddr[gi*ADDR_W +: ADDR_W]),
                .s_axil_awprot   (s_axil_awprot[gi*3 +: 3]),
                .s_axil_awqos    (s_axil_awqos[gi*4 +: 4]),
                .s_axil_awvalid  (s_axil_awvalid[gi]),
                .s_axil_awready  (s_axil_awready[gi]),
                .s_axil_wdata    (s_axil_wdata[gi*DATA_W +: DATA_W]),
                .s_axil_wstrb    (s_axil_wstrb[gi*STRB_W +: STRB_W]),
                .s_axil_wvalid   (s_axil_wvalid[gi]),
                .s_axil_wready   (s_axil_wready[gi]),
                .s_axil_bresp    (s_axil_bresp[gi*2 +: 2]),
                .s_axil_bvalid   (s_axil_bvalid[gi]),
                .s_axil_bready   (s_axil_bready[gi]),
                .s_axil_araddr   (s_axil_araddr[gi*ADDR_W +: ADDR_W]),
                .s_axil_arprot   (s_axil_arprot[gi*3 +: 3]),
                .s_axil_arqos    (s_axil_arqos[gi*4 +: 4]),
                .s_axil_arvalid  (s_axil_arvalid[gi]),
                .s_axil_arready  (s_axil_arready[gi]),
                .s_axil_rdata    (s_axil_rdata[gi*DATA_W +: DATA_W]),
                .s_axil_rresp    (s_axil_rresp[gi*2 +: 2]),
                .s_axil_rvalid   (s_axil_rvalid[gi]),
                .s_axil_rready   (s_axil_rready[gi]),
                .ar_cdc_wr_valid (fe_ar_wr_valid),
                .ar_cdc_wr_ready (fe_ar_wr_ready),
                .ar_cdc_wr_data  (fe_ar_wr_data),
                .wr_cdc_wr_valid (fe_wr_wr_valid),
                .wr_cdc_wr_ready (fe_wr_wr_ready),
                .wr_cdc_wr_data  (fe_wr_wr_data),
                .r_cdc_rd_valid  (fe_r_rd_valid),
                .r_cdc_rd_ready  (fe_r_rd_ready),
                .r_cdc_rd_data   (fe_r_rd_data),
                .b_cdc_rd_valid  (fe_b_rd_valid),
                .b_cdc_rd_ready  (fe_b_rd_ready),
                .b_cdc_rd_data   (fe_b_rd_data)
            );
        end

        // -------------------------------------------------------------------
        // 64 Dedicated Cross-Domain Gray-Code FIFOs (4 initiators x 4 targets)
        // -------------------------------------------------------------------
        for (gi = 0; gi < 4; gi = gi + 1) begin : gen_cdc_i
            for (gj = 0; gj < 4; gj = gj + 1) begin : gen_cdc_j
                axil_xbar_cdc_fifo #(
                    .WIDTH (AR_PKT_W)
                ) u_ar_cdc (
                    .wr_clk   (s_aclk[gi]),
                    .wr_rst_n (s_aresetn[gi]),
                    .wr_valid (ar_wr_valid[gi*4 + gj]),
                    .wr_ready (ar_wr_ready[gi*4 + gj]),
                    .wr_data  (ar_wr_data[(gi*4 + gj)*AR_PKT_W +: AR_PKT_W]),
                    .rd_clk   (m_aclk[gj]),
                    .rd_rst_n (m_aresetn[gj]),
                    .rd_valid (ar_rd_valid[gi*4 + gj]),
                    .rd_ready (ar_rd_ready[gi*4 + gj]),
                    .rd_data  (ar_rd_data[(gi*4 + gj)*AR_PKT_W +: AR_PKT_W])
                );

                axil_xbar_cdc_fifo #(
                    .WIDTH (WR_PKT_W)
                ) u_wr_cdc (
                    .wr_clk   (s_aclk[gi]),
                    .wr_rst_n (s_aresetn[gi]),
                    .wr_valid (wr_wr_valid[gi*4 + gj]),
                    .wr_ready (wr_wr_ready[gi*4 + gj]),
                    .wr_data  (wr_wr_data[(gi*4 + gj)*WR_PKT_W +: WR_PKT_W]),
                    .rd_clk   (m_aclk[gj]),
                    .rd_rst_n (m_aresetn[gj]),
                    .rd_valid (wr_rd_valid[gi*4 + gj]),
                    .rd_ready (wr_rd_ready[gi*4 + gj]),
                    .rd_data  (wr_rd_data[(gi*4 + gj)*WR_PKT_W +: WR_PKT_W])
                );

                axil_xbar_cdc_fifo #(
                    .WIDTH (R_PKT_W)
                ) u_r_cdc (
                    .wr_clk   (m_aclk[gj]),
                    .wr_rst_n (m_aresetn[gj]),
                    .wr_valid (r_wr_valid[gi*4 + gj]),
                    .wr_ready (r_wr_ready[gi*4 + gj]),
                    .wr_data  (r_wr_data[(gi*4 + gj)*R_PKT_W +: R_PKT_W]),
                    .rd_clk   (s_aclk[gi]),
                    .rd_rst_n (s_aresetn[gi]),
                    .rd_valid (r_rd_valid[gi*4 + gj]),
                    .rd_ready (r_rd_ready[gi*4 + gj]),
                    .rd_data  (r_rd_data[(gi*4 + gj)*R_PKT_W +: R_PKT_W])
                );

                axil_xbar_cdc_fifo #(
                    .WIDTH (B_PKT_W)
                ) u_b_cdc (
                    .wr_clk   (m_aclk[gj]),
                    .wr_rst_n (m_aresetn[gj]),
                    .wr_valid (b_wr_valid[gi*4 + gj]),
                    .wr_ready (b_wr_ready[gi*4 + gj]),
                    .wr_data  (b_wr_data[(gi*4 + gj)*B_PKT_W +: B_PKT_W]),
                    .rd_clk   (s_aclk[gi]),
                    .rd_rst_n (s_aresetn[gi]),
                    .rd_valid (b_rd_valid[gi*4 + gj]),
                    .rd_ready (b_rd_ready[gi*4 + gj]),
                    .rd_data  (b_rd_data[(gi*4 + gj)*B_PKT_W +: B_PKT_W])
                );
            end
        end

        // -------------------------------------------------------------------
        // 4 Downstream Target Backends (j = 0..3)
        // -------------------------------------------------------------------
        for (gj = 0; gj < 4; gj = gj + 1) begin : gen_tgt
            wire [3:0]            be_ar_rd_valid;
            wire [3:0]            be_ar_rd_ready;
            wire [4*AR_PKT_W-1:0] be_ar_rd_data;

            wire [3:0]            be_wr_rd_valid;
            wire [3:0]            be_wr_rd_ready;
            wire [4*WR_PKT_W-1:0] be_wr_rd_data;

            wire [3:0]            be_r_wr_valid;
            wire [3:0]            be_r_wr_ready;
            wire [4*R_PKT_W-1:0]  be_r_wr_data;

            wire [3:0]            be_b_wr_valid;
            wire [3:0]            be_b_wr_ready;
            wire [4*B_PKT_W-1:0]  be_b_wr_data;

            for (gi = 0; gi < 4; gi = gi + 1) begin : gen_map_j
                assign be_ar_rd_valid[gi]                             = ar_rd_valid[gi*4 + gj];
                assign ar_rd_ready[gi*4 + gj]                         = be_ar_rd_ready[gi];
                assign be_ar_rd_data[gi*AR_PKT_W +: AR_PKT_W]         = ar_rd_data[(gi*4 + gj)*AR_PKT_W +: AR_PKT_W];

                assign be_wr_rd_valid[gi]                             = wr_rd_valid[gi*4 + gj];
                assign wr_rd_ready[gi*4 + gj]                         = be_wr_rd_ready[gi];
                assign be_wr_rd_data[gi*WR_PKT_W +: WR_PKT_W]         = wr_rd_data[(gi*4 + gj)*WR_PKT_W +: WR_PKT_W];

                assign r_wr_valid[gi*4 + gj]                          = be_r_wr_valid[gi];
                assign be_r_wr_ready[gi]                              = r_wr_ready[gi*4 + gj];
                assign r_wr_data[(gi*4 + gj)*R_PKT_W +: R_PKT_W]      = be_r_wr_data[gi*R_PKT_W +: R_PKT_W];

                assign b_wr_valid[gi*4 + gj]                          = be_b_wr_valid[gi];
                assign be_b_wr_ready[gi]                              = b_wr_ready[gi*4 + gj];
                assign b_wr_data[(gi*4 + gj)*B_PKT_W +: B_PKT_W]      = be_b_wr_data[gi*B_PKT_W +: B_PKT_W];
            end

            axil_xbar_target_be #(
                .ADDR_W (ADDR_W),
                .DATA_W (DATA_W)
            ) u_be (
                .clk             (m_aclk[gj]),
                .rst_n           (m_aresetn[gj]),
                .ar_cdc_rd_valid (be_ar_rd_valid),
                .ar_cdc_rd_ready (be_ar_rd_ready),
                .ar_cdc_rd_data  (be_ar_rd_data),
                .wr_cdc_rd_valid (be_wr_rd_valid),
                .wr_cdc_rd_ready (be_wr_rd_ready),
                .wr_cdc_rd_data  (be_wr_rd_data),
                .r_cdc_wr_valid  (be_r_wr_valid),
                .r_cdc_wr_ready  (be_r_wr_ready),
                .r_cdc_wr_data   (be_r_wr_data),
                .b_cdc_wr_valid  (be_b_wr_valid),
                .b_cdc_wr_ready  (be_b_wr_ready),
                .b_cdc_wr_data   (be_b_wr_data),
                .m_axil_awaddr   (m_axil_awaddr[gj*ADDR_W +: ADDR_W]),
                .m_axil_awprot   (m_axil_awprot[gj*3 +: 3]),
                .m_axil_awqos    (m_axil_awqos[gj*4 +: 4]),
                .m_axil_awvalid  (m_axil_awvalid[gj]),
                .m_axil_awready  (m_axil_awready[gj]),
                .m_axil_wdata    (m_axil_wdata[gj*DATA_W +: DATA_W]),
                .m_axil_wstrb    (m_axil_wstrb[gj*STRB_W +: STRB_W]),
                .m_axil_wvalid   (m_axil_wvalid[gj]),
                .m_axil_wready   (m_axil_wready[gj]),
                .m_axil_bresp    (m_axil_bresp[gj*2 +: 2]),
                .m_axil_bvalid   (m_axil_bvalid[gj]),
                .m_axil_bready   (m_axil_bready[gj]),
                .m_axil_araddr   (m_axil_araddr[gj*ADDR_W +: ADDR_W]),
                .m_axil_arprot   (m_axil_arprot[gj*3 +: 3]),
                .m_axil_arqos    (m_axil_arqos[gj*4 +: 4]),
                .m_axil_arvalid  (m_axil_arvalid[gj]),
                .m_axil_arready  (m_axil_arready[gj]),
                .m_axil_rdata    (m_axil_rdata[gj*DATA_W +: DATA_W]),
                .m_axil_rresp    (m_axil_rresp[gj*2 +: 2]),
                .m_axil_rvalid   (m_axil_rvalid[gj]),
                .m_axil_rready   (m_axil_rready[gj])
            );
        end
    endgenerate

endmodule
