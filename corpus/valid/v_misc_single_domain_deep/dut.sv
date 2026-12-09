module v_misc_single_domain_deep (
    input  logic        clk,
    input  logic        rst_n,
    input  logic        we,
    input  logic [3:0]  waddr,
    input  logic [15:0] wdata,
    input  logic [3:0]  raddr,
    output logic [15:0] rdata_out
);
    logic [15:0] mem [0:15];
    always_ff @(posedge clk) begin
        if (we) mem[waddr] <= wdata;
    end

    logic [15:0] s0, s1, s2;
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            s0 <= 16'd0; s1 <= 16'd0; s2 <= 16'd0;
        end else begin
            s0 <= mem[raddr];
            s1 <= (s0 ^ {s0[7:0], s0[15:8]}) + 16'h1357;
            s2 <= s1 ^ (s1 >> 3);
        end
    end
    assign rdata_out = s2;
endmodule
